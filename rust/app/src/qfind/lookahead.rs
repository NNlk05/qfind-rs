use std::alloc::Layout;
use std::mem::MaybeUninit;
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering, fence};

use super::queue::Row;
use super::rule::Phases;
use super::tables::{
    BuildScratch, EXT33_MAX_WIDTH, FactoredTables, PairTables, Tables, U8_MAX_WIDTH, eff_w,
    fac_high_half_bits, fac_high_half_shift, fac_high_offsets_per_pair, fac_high_result_bits,
    fac_low_half_bits, fac_low_offsets_per_pair, fac_low_result_bits, fac_wrap_len, pair_mask_u64s,
};

#[cfg(test)]
#[inline(always)]
fn split_cache_slot_shift(key: u64, shift: u32) -> usize {
    (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> shift) as usize
}

const OVSET_WORDS: usize = 16;
/// Lower 48 bits of `SplitMeta::key` hold `(ctx << 8) | r11` (<= 48 bits for all `W <= 14`);
/// upper 16 bits hold the non-zero word mask `word_mask: u16` of the 16-word `AlignedSet` (O29).
const SPLIT_KEY_MASK: u64 = (1u64 << 48) - 1;

/// Sentinel stored in `LookaheadLevel::tables22_pair[i12]` when `row12` has no valid `row23` /
/// `U33[i12]` continuation across all `row13` in `list13` (O7, O14).
const DEAD_TABLE_PTR: *const u8 = ptr::without_provenance(1);

/// Load `mask_u64s` (`1`, `2`, or `4` for `W <= 8`) mask words from a flat per-entry array.
#[inline(always)]
fn load_mask_words(src: &[u64], off: usize, mask_u64s: usize) -> [u64; 4] {
    let mut m = [0u64; 4];
    // SAFETY: Callers guarantee `off + mask_u64s <= src.len()`.
    unsafe {
        m[0] = *src.get_unchecked(off);
        if mask_u64s >= 2 {
            m[1] = *src.get_unchecked(off + 1);
        }
        if mask_u64s >= 4 {
            m[2] = *src.get_unchecked(off + 2);
            m[3] = *src.get_unchecked(off + 3);
        }
    }
    m
}

/// Store `mask_u64s` (`1`, `2`, or `4` for `W <= 8`) mask words into a flat per-entry array.
#[inline(always)]
fn store_mask_words(dst: &mut [u64], off: usize, m: [u64; 4], mask_u64s: usize) {
    // SAFETY: Callers guarantee `off + mask_u64s <= dst.len()`.
    unsafe {
        *dst.get_unchecked_mut(off) = m[0];
        if mask_u64s >= 2 {
            *dst.get_unchecked_mut(off + 1) = m[1];
        }
        if mask_u64s >= 4 {
            *dst.get_unchecked_mut(off + 2) = m[2];
            *dst.get_unchecked_mut(off + 3) = m[3];
        }
    }
}

#[inline(always)]
fn prefetch_line(ptr: *const u8) {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: `_mm_prefetch` is a non-faulting read prefetch hint on a valid address.
    unsafe {
        core::arch::x86_64::_mm_prefetch(ptr.cast::<i8>(), core::arch::x86_64::_MM_HINT_T0);
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: `prfm pldl1keep` is a non-faulting read prefetch hint on a valid address.
    unsafe {
        core::arch::asm!(
            "prfm pldl1keep, [{p}]",
            p = in(reg) ptr,
            options(readonly, nostack, preserves_flags),
        );
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    let _ = ptr;
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CacheEntry {
    pub id1: u64,
    pub id2: u64,
    pub id3: u64,
    pub rows_key: i32,
    pub r: i32,
}

// SAFETY: `CacheEntry` is `#[repr(C)]` plain integers (`u64`, `i32`), non-ZST, valid when all-zero.
unsafe impl super::sys::Zeroable for CacheEntry {}

#[repr(C, align(16))]
struct SplitMeta {
    seq: AtomicU64,
    key: AtomicU64,
}

#[repr(C, align(128))]
struct AlignedSet([AtomicU64; OVSET_WORDS]);

#[repr(align(32))]
#[derive(Clone, Copy)]
struct LocalSet([u64; OVSET_WORDS]);

impl LocalSet {
    const ZERO: Self = Self([0u64; OVSET_WORDS]);
}

#[inline(always)]
fn set_or_into_mask(acc: &mut LocalSet, rhs: &LocalSet, mut wm: u16) {
    while wm != 0 {
        let w = wm.trailing_zeros() as usize;
        wm &= wm - 1;
        acc.0[w] |= rhs.0[w];
    }
}

#[inline(always)]
fn set_intersects_mask(a: &LocalSet, b: &LocalSet, mut common_w: u16) -> bool {
    let mut any = 0u64;
    while common_w != 0 {
        let w = common_w.trailing_zeros() as usize;
        common_w &= common_w - 1;
        any |= a.0[w] & b.0[w];
    }
    any != 0
}

#[inline(always)]
fn load_set_masked_relaxed(src: &AlignedSet, mut wm: u16) -> LocalSet {
    let mut out = LocalSet::ZERO;
    while wm != 0 {
        let w = wm.trailing_zeros() as usize;
        wm &= wm - 1;
        out.0[w] = src.0[w].load(Ordering::Relaxed);
    }
    out
}

#[inline(always)]
fn store_set_masked_relaxed(dst: &AlignedSet, val: &LocalSet, mut wm: u16) {
    while wm != 0 {
        let w = wm.trailing_zeros() as usize;
        wm &= wm - 1;
        dst.0[w].store(val.0[w], Ordering::Relaxed);
    }
}

#[inline(always)]
fn u33_nibble_wide(b22: u64, u33: &[u64; 4]) -> u64 {
    #[cfg(target_arch = "aarch64")]
    {
        use core::arch::aarch64::{
            vaddq_u64, vaddvq_u64, vandq_u64, vcgtq_u64, vdupq_n_u64, vld1q_u64,
        };
        const W01: [u64; 2] = [1, 2];
        const W23: [u64; 2] = [4, 8];
        // SAFETY: `u33` has four `u64`s, so both 128-bit loads are in bounds; NEON is
        // mandatory on aarch64.
        unsafe {
            let b = vdupq_n_u64(b22);
            let z = vdupq_n_u64(0);
            let n01 = vcgtq_u64(vandq_u64(vld1q_u64(u33.as_ptr()), b), z);
            let n23 = vcgtq_u64(vandq_u64(vld1q_u64(u33.as_ptr().add(2)), b), z);
            let lo = vandq_u64(n01, vld1q_u64(W01.as_ptr()));
            let hi = vandq_u64(n23, vld1q_u64(W23.as_ptr()));
            vaddvq_u64(vaddq_u64(lo, hi))
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        u64::from((b22 & u33[0]) != 0)
            | (u64::from((b22 & u33[1]) != 0) << 1)
            | (u64::from((b22 & u33[2]) != 0) << 2)
            | (u64::from((b22 & u33[3]) != 0) << 3)
    }
}

#[inline(always)]
fn u33_nibble_narrow(b22: u64, u33: &[u32; 4]) -> u64 {
    #[cfg(target_arch = "aarch64")]
    {
        use core::arch::aarch64::{vaddvq_u32, vandq_u32, vcgtq_u32, vdupq_n_u32, vld1q_u32};
        const WEIGHTS: [u32; 4] = [1, 2, 4, 8];
        // SAFETY: `u33` has four `u32`s, so the 128-bit load is in bounds; NEON is mandatory
        // on aarch64.
        unsafe {
            let b = vdupq_n_u32(b22 as u32);
            let z = vdupq_n_u32(0);
            let n = vcgtq_u32(vandq_u32(vld1q_u32(u33.as_ptr()), b), z);
            u64::from(vaddvq_u32(vandq_u32(n, vld1q_u32(WEIGHTS.as_ptr()))))
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let b = b22 as u32;
        u64::from((b & u33[0]) != 0)
            | (u64::from((b & u33[1]) != 0) << 1)
            | (u64::from((b & u33[2]) != 0) << 2)
            | (u64::from((b & u33[3]) != 0) << 3)
    }
}

#[inline(always)]
fn set_or_into_4(acc: &mut LocalSet, rhs: &LocalSet, base: usize) {
    acc.0[base] |= rhs.0[base];
    acc.0[base + 1] |= rhs.0[base + 1];
    acc.0[base + 2] |= rhs.0[base + 2];
    acc.0[base + 3] |= rhs.0[base + 3];
}

#[inline(always)]
fn set_intersects_4(a: &LocalSet, b: &LocalSet, base: usize) -> bool {
    ((a.0[base] & b.0[base])
        | (a.0[base + 1] & b.0[base + 1])
        | (a.0[base + 2] & b.0[base + 2])
        | (a.0[base + 3] & b.0[base + 3]))
        != 0
}

#[cfg(any(test, not(any(target_arch = "aarch64", target_arch = "x86_64"))))]
#[inline(always)]
fn set_or_into_scalar(acc: &mut LocalSet, rhs: &LocalSet) {
    for w in 0..OVSET_WORDS {
        acc.0[w] |= rhs.0[w];
    }
}

#[cfg(any(test, not(any(target_arch = "aarch64", target_arch = "x86_64"))))]
#[inline(always)]
fn set_intersects_scalar(a: &LocalSet, b: &LocalSet) -> bool {
    let mut any = 0u64;
    for w in 0..OVSET_WORDS {
        any |= a.0[w] & b.0[w];
    }
    any != 0
}

#[cfg(any(test, not(any(target_arch = "aarch64", target_arch = "x86_64"))))]
#[inline(always)]
fn set_is_zero_scalar(a: &LocalSet) -> bool {
    let mut any = 0u64;
    for &word in &a.0 {
        any |= word;
    }
    any == 0
}

#[cfg(target_arch = "x86_64")]
static HAS_AVX2: OnceLock<bool> = OnceLock::new();

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn has_avx2() -> bool {
    *HAS_AVX2.get_or_init(|| std::arch::is_x86_feature_detected!("avx2"))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
// SAFETY: Caller checks `has_avx2()`. `LocalSet` is 32-byte aligned with 16 `u64`s (4 × 256-bit).
unsafe fn set_or_into_avx2(acc: &mut LocalSet, rhs: &LocalSet) {
    use core::arch::x86_64::{__m256i, _mm256_load_si256, _mm256_or_si256, _mm256_store_si256};
    let ap = acc.0.as_mut_ptr().cast::<__m256i>();
    let rp = rhs.0.as_ptr().cast::<__m256i>();
    for i in 0..4usize {
        // SAFETY: `i < 4`, so `ap.add(i)` and `rp.add(i)` are in-bounds 32-byte aligned pointers.
        unsafe {
            let a = _mm256_load_si256(ap.add(i));
            let b = _mm256_load_si256(rp.add(i));
            _mm256_store_si256(ap.add(i), _mm256_or_si256(a, b));
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
// SAFETY: Caller checks `has_avx2()`. `LocalSet` is 32-byte aligned with 16 `u64`s (4 × 256-bit).
unsafe fn set_intersects_avx2(a: &LocalSet, b: &LocalSet) -> bool {
    use core::arch::x86_64::{
        __m256i, _mm256_and_si256, _mm256_load_si256, _mm256_or_si256, _mm256_testz_si256,
    };
    let ap = a.0.as_ptr().cast::<__m256i>();
    let bp = b.0.as_ptr().cast::<__m256i>();
    // SAFETY: `ap.add(0..4)` and `bp.add(0..4)` are in-bounds 32-byte aligned pointers.
    unsafe {
        let v0 = _mm256_and_si256(_mm256_load_si256(ap), _mm256_load_si256(bp));
        let v1 = _mm256_and_si256(_mm256_load_si256(ap.add(1)), _mm256_load_si256(bp.add(1)));
        let v2 = _mm256_and_si256(_mm256_load_si256(ap.add(2)), _mm256_load_si256(bp.add(2)));
        let v3 = _mm256_and_si256(_mm256_load_si256(ap.add(3)), _mm256_load_si256(bp.add(3)));
        let any = _mm256_or_si256(_mm256_or_si256(v0, v1), _mm256_or_si256(v2, v3));
        _mm256_testz_si256(any, any) == 0
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
// SAFETY: Caller checks `has_avx2()`. `LocalSet` is 32-byte aligned with 16 `u64`s (4 × 256-bit).
unsafe fn set_is_zero_avx2(a: &LocalSet) -> bool {
    use core::arch::x86_64::{__m256i, _mm256_load_si256, _mm256_or_si256, _mm256_testz_si256};
    let ap = a.0.as_ptr().cast::<__m256i>();
    // SAFETY: `ap.add(0..4)` are in-bounds 32-byte aligned pointers.
    unsafe {
        let v0 = _mm256_load_si256(ap);
        let v1 = _mm256_load_si256(ap.add(1));
        let v2 = _mm256_load_si256(ap.add(2));
        let v3 = _mm256_load_si256(ap.add(3));
        let any = _mm256_or_si256(_mm256_or_si256(v0, v1), _mm256_or_si256(v2, v3));
        _mm256_testz_si256(any, any) != 0
    }
}

#[inline(always)]
fn set_or_into(acc: &mut LocalSet, rhs: &LocalSet) {
    #[cfg(target_arch = "aarch64")]
    {
        use core::arch::aarch64::{vld1q_u64, vorrq_u64, vst1q_u64};
        let ap = acc.0.as_mut_ptr();
        let rp = rhs.0.as_ptr();
        // SAFETY: `LocalSet` contains 16 `u64`s (8 × 128-bit NEON vectors); all indices `2*i < 16`.
        unsafe {
            for i in 0..8usize {
                let off = i * 2;
                let a = vld1q_u64(ap.add(off));
                let b = vld1q_u64(rp.add(off));
                vst1q_u64(ap.add(off), vorrq_u64(a, b));
            }
        }
    }
    #[cfg(target_arch = "x86_64")]
    {
        if has_avx2() {
            // SAFETY: `has_avx2()` verified AVX2 support at runtime.
            unsafe {
                set_or_into_avx2(acc, rhs);
            }
            return;
        }
        use core::arch::x86_64::{__m128i, _mm_load_si128, _mm_or_si128, _mm_store_si128};
        let ap = acc.0.as_mut_ptr().cast::<__m128i>();
        let rp = rhs.0.as_ptr().cast::<__m128i>();
        // SAFETY: `LocalSet` is 32-byte aligned with 16 `u64`s (8 × 128-bit SSE2 vectors).
        unsafe {
            for i in 0..8usize {
                let a = _mm_load_si128(ap.add(i));
                let b = _mm_load_si128(rp.add(i));
                _mm_store_si128(ap.add(i), _mm_or_si128(a, b));
            }
        }
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    set_or_into_scalar(acc, rhs);
}

#[inline(always)]
fn set_intersects(a: &LocalSet, b: &LocalSet) -> bool {
    #[cfg(target_arch = "aarch64")]
    {
        use core::arch::aarch64::{
            vandq_u64, vld1q_u64, vmaxvq_u32, vorrq_u64, vreinterpretq_u32_u64,
        };
        let ap = a.0.as_ptr();
        let bp = b.0.as_ptr();
        // SAFETY: `LocalSet` contains 16 `u64`s (8 × 128-bit NEON vectors).
        unsafe {
            let mut acc0 = vandq_u64(vld1q_u64(ap), vld1q_u64(bp));
            let mut acc1 = vandq_u64(vld1q_u64(ap.add(2)), vld1q_u64(bp.add(2)));
            for i in (4..16usize).step_by(4) {
                acc0 = vorrq_u64(acc0, vandq_u64(vld1q_u64(ap.add(i)), vld1q_u64(bp.add(i))));
                acc1 = vorrq_u64(
                    acc1,
                    vandq_u64(vld1q_u64(ap.add(i + 2)), vld1q_u64(bp.add(i + 2))),
                );
            }
            let any = vorrq_u64(acc0, acc1);
            vmaxvq_u32(vreinterpretq_u32_u64(any)) != 0
        }
    }
    #[cfg(target_arch = "x86_64")]
    {
        if has_avx2() {
            // SAFETY: `has_avx2()` verified AVX2 support at runtime.
            return unsafe { set_intersects_avx2(a, b) };
        }
        use core::arch::x86_64::{
            __m128i, _mm_and_si128, _mm_cmpeq_epi8, _mm_load_si128, _mm_movemask_epi8,
            _mm_or_si128, _mm_setzero_si128,
        };
        let ap = a.0.as_ptr().cast::<__m128i>();
        let bp = b.0.as_ptr().cast::<__m128i>();
        // SAFETY: `LocalSet` is 32-byte aligned with 16 `u64`s (8 × 128-bit SSE2 vectors).
        unsafe {
            let mut acc0 = _mm_and_si128(_mm_load_si128(ap), _mm_load_si128(bp));
            let mut acc1 = _mm_and_si128(_mm_load_si128(ap.add(1)), _mm_load_si128(bp.add(1)));
            for i in (2..8usize).step_by(2) {
                acc0 = _mm_or_si128(
                    acc0,
                    _mm_and_si128(_mm_load_si128(ap.add(i)), _mm_load_si128(bp.add(i))),
                );
                acc1 = _mm_or_si128(
                    acc1,
                    _mm_and_si128(_mm_load_si128(ap.add(i + 1)), _mm_load_si128(bp.add(i + 1))),
                );
            }
            let any = _mm_or_si128(acc0, acc1);
            _mm_movemask_epi8(_mm_cmpeq_epi8(any, _mm_setzero_si128())) != 0xFFFF
        }
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    set_intersects_scalar(a, b)
}

#[cfg(test)]
#[inline(always)]
fn set_is_zero(a: &LocalSet) -> bool {
    #[cfg(target_arch = "aarch64")]
    {
        use core::arch::aarch64::{vld1q_u64, vmaxvq_u32, vorrq_u64, vreinterpretq_u32_u64};
        let ap = a.0.as_ptr();
        // SAFETY: `LocalSet` contains 16 `u64`s (8 × 128-bit NEON vectors).
        unsafe {
            let mut acc0 = vld1q_u64(ap);
            let mut acc1 = vld1q_u64(ap.add(2));
            for i in (4..16usize).step_by(4) {
                acc0 = vorrq_u64(acc0, vld1q_u64(ap.add(i)));
                acc1 = vorrq_u64(acc1, vld1q_u64(ap.add(i + 2)));
            }
            let any = vorrq_u64(acc0, acc1);
            vmaxvq_u32(vreinterpretq_u32_u64(any)) == 0
        }
    }
    #[cfg(target_arch = "x86_64")]
    {
        if has_avx2() {
            // SAFETY: `has_avx2()` verified AVX2 support at runtime.
            return unsafe { set_is_zero_avx2(a) };
        }
        use core::arch::x86_64::{
            __m128i, _mm_cmpeq_epi8, _mm_load_si128, _mm_movemask_epi8, _mm_or_si128,
            _mm_setzero_si128,
        };
        let ap = a.0.as_ptr().cast::<__m128i>();
        // SAFETY: `LocalSet` is 32-byte aligned with 16 `u64`s (8 × 128-bit SSE2 vectors).
        unsafe {
            let mut acc0 = _mm_load_si128(ap);
            let mut acc1 = _mm_load_si128(ap.add(1));
            for i in (2..8usize).step_by(2) {
                acc0 = _mm_or_si128(acc0, _mm_load_si128(ap.add(i)));
                acc1 = _mm_or_si128(acc1, _mm_load_si128(ap.add(i + 1)));
            }
            let any = _mm_or_si128(acc0, acc1);
            _mm_movemask_epi8(_mm_cmpeq_epi8(any, _mm_setzero_si128())) == 0xFFFF
        }
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    set_is_zero_scalar(a)
}

/// Structure-of-Arrays (SoA) lock-free split cache table (O2, O12):
/// - `meta[N]`: 16-byte `{ seq, key }` entries (4 per 64B line, 8 per 128B line)
/// - `sets[N]`: 128-byte aligned `[AtomicU64; 16]` payload entries (0 cross-slot false sharing)
///
/// Backed by `sys::AlignedMmap` (2 MiB hugepages on Linux for `>= 2 MiB`).
struct SplitCacheTable {
    _meta_map: super::sys::AlignedMmap,
    _sets_map: super::sys::AlignedMmap,
    meta: *mut SplitMeta,
    sets: *mut AlignedSet,
    len: usize,
}

// SAFETY: Every field of `SplitMeta` and `AlignedSet` is `AtomicU64`; both mappings are owned by
// `SplitCacheTable` and valid for `len` entries until drop.
unsafe impl Send for SplitCacheTable {}
// SAFETY: All accesses to `SplitMeta` and `AlignedSet` fields are atomic (`AtomicU64`) and
// immutable in layout.
unsafe impl Sync for SplitCacheTable {}

impl SplitCacheTable {
    fn new_zeroed(len: usize, bits: usize) -> Self {
        let meta_layout = Layout::array::<SplitMeta>(len).unwrap_or_else(|_| {
            eprintln!("Unable to allocate the split lookahead cache (--split-cache-bits {bits})");
            std::process::exit(1);
        });
        let sets_layout = Layout::array::<AlignedSet>(len).unwrap_or_else(|_| {
            eprintln!("Unable to allocate the split lookahead cache (--split-cache-bits {bits})");
            std::process::exit(1);
        });
        let meta_map =
            super::sys::AlignedMmap::new_zeroed(meta_layout.size()).unwrap_or_else(|| {
                eprintln!(
                    "Unable to allocate the split lookahead cache (--split-cache-bits {bits})"
                );
                std::process::exit(1);
            });
        let sets_map =
            super::sys::AlignedMmap::new_zeroed(sets_layout.size()).unwrap_or_else(|| {
                eprintln!(
                    "Unable to allocate the split lookahead cache (--split-cache-bits {bits})"
                );
                std::process::exit(1);
            });
        let meta_raw = meta_map.as_mut_ptr();
        let sets_raw = sets_map.as_mut_ptr();
        debug_assert_eq!((meta_raw as usize) % std::mem::align_of::<SplitMeta>(), 0);
        debug_assert_eq!((sets_raw as usize) % std::mem::align_of::<AlignedSet>(), 0);
        Self {
            _meta_map: meta_map,
            _sets_map: sets_map,
            meta: meta_raw.cast::<SplitMeta>(),
            sets: sets_raw.cast::<AlignedSet>(),
            len,
        }
    }

    /// # Safety
    /// Caller must guarantee `idx < self.len`.
    #[inline(always)]
    unsafe fn meta_unchecked(&self, idx: usize) -> &SplitMeta {
        debug_assert!(idx < self.len);
        // SAFETY: Caller guarantees `idx < self.len` (`1 << bits`).
        unsafe { &*self.meta.add(idx) }
    }

    /// # Safety
    /// Caller must guarantee `idx < self.len`.
    #[inline(always)]
    unsafe fn set_unchecked(&self, idx: usize) -> &AlignedSet {
        debug_assert!(idx < self.len);
        // SAFETY: Caller guarantees `idx < self.len` (`1 << bits`).
        unsafe { &*self.sets.add(idx) }
    }
}

pub struct SplitCache {
    bits: usize,
    shift: u32,
    tables: OnceLock<[SplitCacheTable; 2]>,
}

impl SplitCache {
    pub fn new(bits: i32) -> Self {
        let b = (bits as usize).clamp(1, 32);
        Self {
            bits: b,
            shift: (64 - b) as u32,
            tables: OnceLock::new(),
        }
    }

    pub fn init_eager(&self) {
        let _ = self.get_or_alloc();
    }

    fn get_or_alloc(&self) -> &[SplitCacheTable; 2] {
        self.tables.get_or_init(|| {
            let n = 1usize << self.bits;
            [
                SplitCacheTable::new_zeroed(n, self.bits),
                SplitCacheTable::new_zeroed(n, self.bits),
            ]
        })
    }

    #[inline(always)]
    fn prefetch_meta_idx(tab: &SplitCacheTable, idx: usize) {
        // SAFETY: `idx = (h >> shift) < tab.len`.
        let meta_ptr = (unsafe { tab.meta_unchecked(idx) } as *const SplitMeta).cast::<u8>();
        prefetch_line(meta_ptr);
    }

    #[inline(always)]
    fn prefetch_sets_idx(tab: &SplitCacheTable, idx: usize) {
        // SAFETY: `idx = (h >> shift) < tab.len`.
        let set_ptr = (unsafe { tab.set_unchecked(idx) } as *const AlignedSet).cast::<u8>();
        prefetch_line(set_ptr);
        // SAFETY: `set_ptr` points to a 128-byte `AlignedSet`; offset 64 is the second 64B line.
        unsafe {
            prefetch_line(set_ptr.add(64));
        }
    }

    #[inline(always)]
    fn prefetch_cache_idx(tab: &SplitCacheTable, idx: usize) {
        Self::prefetch_meta_idx(tab, idx);
        Self::prefetch_sets_idx(tab, idx);
    }

    #[inline(never)]
    fn compute_and_store_miss_w<const W: usize>(
        tab: &SplitCacheTable,
        idx: usize,
        key: u64,
        fac: &FactoredTables,
        sl: &mut SplitLevel,
        high: usize,
    ) -> (LocalSet, u16) {
        debug_assert!(key <= SPLIT_KEY_MASK);
        let r11 = (key & 0xFF) as usize;
        let mut set = LocalSet::ZERO;
        let wm = if high != 0 {
            split_half_set_w::<W, true>(fac, sl, r11, &mut set.0)
        } else {
            split_half_set_w::<W, false>(fac, sl, r11, &mut set.0)
        };

        // SAFETY: `idx = (h >> shift) < tab.len`.
        let m = unsafe { tab.meta_unchecked(idx) };
        let old = m.seq.load(Ordering::Relaxed);
        if (old & 1) == 0
            && m.seq
                .compare_exchange(
                    old,
                    old.wrapping_add(1),
                    Ordering::Acquire,
                    Ordering::Relaxed,
                )
                .is_ok()
        {
            fence(Ordering::Release);
            m.key.store((u64::from(wm) << 48) | key, Ordering::Relaxed);
            if wm != 0 {
                // SAFETY: `idx = (h >> shift) < tab.len`.
                store_set_masked_relaxed(unsafe { tab.set_unchecked(idx) }, &set, wm);
            }
            m.seq.store(old.wrapping_add(2), Ordering::Release);
        }
        (set, wm)
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn lookup_direct_w<const W: usize, const KNOWN13: bool>(
        tab: &SplitCacheTable,
        l0: &mut L0SplitTable,
        key: u64,
        idx: usize,
        l0_idx: usize,
        fac: &FactoredTables,
        sl: &mut SplitLevel,
        high: usize,
        known13_base: usize,
    ) -> (LocalSet, u16) {
        debug_assert!(key <= SPLIT_KEY_MASK);
        // SAFETY: `l0_idx < L0_SPLIT_LEN`.
        unsafe {
            if *l0.keys.get_unchecked(l0_idx) == key {
                let wm = *l0.word_masks.get_unchecked(l0_idx);
                if wm == 0 {
                    return (LocalSet::ZERO, 0);
                }
                let s = l0.sets.get_unchecked(l0_idx);
                if KNOWN13 {
                    let mut out = LocalSet::ZERO;
                    out.0[known13_base] = s.0[known13_base];
                    out.0[known13_base + 1] = s.0[known13_base + 1];
                    out.0[known13_base + 2] = s.0[known13_base + 2];
                    out.0[known13_base + 3] = s.0[known13_base + 3];
                    return (out, wm);
                }
                return (*s, wm);
            }
        }
        // Meta and set lines are independent addresses; start the set fetch in parallel with
        // the metadata load instead of serializing two cache misses.
        Self::prefetch_sets_idx(tab, idx);
        // SAFETY: `idx = (h >> shift) < tab.len`.
        let m = unsafe { tab.meta_unchecked(idx) };
        let seq = m.seq.load(Ordering::Acquire);
        if seq != 0 && (seq & 1) == 0 {
            let packed = m.key.load(Ordering::Relaxed);
            if (packed & SPLIT_KEY_MASK) == key {
                let wm = (packed >> 48) as u16;
                let got = if wm == 0 {
                    LocalSet::ZERO
                } else {
                    // SAFETY: `idx = (h >> shift) < tab.len`.
                    load_set_masked_relaxed(unsafe { tab.set_unchecked(idx) }, wm)
                };
                fence(Ordering::Acquire);
                if m.seq.load(Ordering::Relaxed) == seq {
                    // SAFETY: `l0_idx < L0_SPLIT_LEN`.
                    unsafe {
                        *l0.keys.get_unchecked_mut(l0_idx) = key;
                        *l0.word_masks.get_unchecked_mut(l0_idx) = wm;
                        if wm != 0 {
                            let dst = l0.sets.get_unchecked_mut(l0_idx);
                            if KNOWN13 {
                                dst.0[known13_base] = got.0[known13_base];
                                dst.0[known13_base + 1] = got.0[known13_base + 1];
                                dst.0[known13_base + 2] = got.0[known13_base + 2];
                                dst.0[known13_base + 3] = got.0[known13_base + 3];
                            } else {
                                *dst = got;
                            }
                        }
                    }
                    return (got, wm);
                }
            }
        }
        let (got, wm) = Self::compute_and_store_miss_w::<W>(tab, idx, key, fac, sl, high);
        // SAFETY: `l0_idx < L0_SPLIT_LEN`.
        unsafe {
            *l0.keys.get_unchecked_mut(l0_idx) = key;
            *l0.word_masks.get_unchecked_mut(l0_idx) = wm;
            if wm != 0 {
                let dst = l0.sets.get_unchecked_mut(l0_idx);
                if KNOWN13 {
                    dst.0[known13_base] = got.0[known13_base];
                    dst.0[known13_base + 1] = got.0[known13_base + 1];
                    dst.0[known13_base + 2] = got.0[known13_base + 2];
                    dst.0[known13_base + 3] = got.0[known13_base + 3];
                } else {
                    *dst = got;
                }
            }
        }
        (got, wm)
    }

    /// Fused cache lookup + early-exit intersection + optional `false`-path accumulation + L0
    /// promotion with `word_mask` zero/disjoint skip (O29).
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn lookup_intersects_and_accum_w<const W: usize, const KNOWN13: bool, const ACCUM: bool>(
        tab: &SplitCacheTable,
        l0: &mut L0SplitTable,
        key: u64,
        idx: usize,
        l0_idx: usize,
        fac: &FactoredTables,
        sl: &mut SplitLevel,
        high: usize,
        known13_base: usize,
        target: &LocalSet,
        target_mask: u16,
        acc: &mut LocalSet,
        acc_wm: &mut u16,
    ) -> bool {
        debug_assert!(key <= SPLIT_KEY_MASK);
        // SAFETY: `l0_idx < L0_SPLIT_LEN`.
        unsafe {
            if *l0.keys.get_unchecked(l0_idx) == key {
                let wm = *l0.word_masks.get_unchecked(l0_idx);
                if wm == 0 {
                    return false;
                }
                let s = l0.sets.get_unchecked(l0_idx);
                let common_w = wm & target_mask;
                if common_w != 0 {
                    let hit = if KNOWN13 {
                        set_intersects_4(s, target, known13_base)
                    } else if common_w.count_ones() >= 5 {
                        set_intersects(s, target)
                    } else {
                        set_intersects_mask(s, target, common_w)
                    };
                    if hit {
                        return true;
                    }
                }
                if ACCUM {
                    if KNOWN13 {
                        set_or_into_4(acc, s, known13_base);
                    } else if wm.count_ones() >= 6 {
                        set_or_into(acc, s);
                    } else {
                        set_or_into_mask(acc, s, wm);
                    }
                    *acc_wm |= wm;
                }
                return false;
            }
        }
        // Meta and set lines are independent addresses; start the set fetch in parallel with
        // the metadata load instead of serializing two cache misses.
        Self::prefetch_sets_idx(tab, idx);
        // SAFETY: `idx = (h >> shift) < tab.len`.
        let m = unsafe { tab.meta_unchecked(idx) };
        let seq = m.seq.load(Ordering::Acquire);
        if seq != 0 && (seq & 1) == 0 {
            let packed = m.key.load(Ordering::Relaxed);
            if (packed & SPLIT_KEY_MASK) == key {
                let wm = (packed >> 48) as u16;
                if wm == 0 {
                    fence(Ordering::Acquire);
                    if m.seq.load(Ordering::Relaxed) == seq {
                        // SAFETY: `l0_idx < L0_SPLIT_LEN`.
                        unsafe {
                            *l0.keys.get_unchecked_mut(l0_idx) = key;
                            *l0.word_masks.get_unchecked_mut(l0_idx) = 0;
                        }
                        return false;
                    }
                } else {
                    let common_w = wm & target_mask;
                    if !ACCUM && common_w == 0 {
                        fence(Ordering::Acquire);
                        if m.seq.load(Ordering::Relaxed) == seq {
                            return false;
                        }
                    } else {
                        // Load all active words in `wm` so we can intersect, promote into L0, and
                        // (when `ACCUM`) accumulate into the side cache in one pass.
                        // SAFETY: `idx = (h >> shift) < tab.len`.
                        let got = load_set_masked_relaxed(unsafe { tab.set_unchecked(idx) }, wm);
                        fence(Ordering::Acquire);
                        if m.seq.load(Ordering::Relaxed) == seq {
                            // SAFETY: `l0_idx < L0_SPLIT_LEN`.
                            unsafe {
                                *l0.keys.get_unchecked_mut(l0_idx) = key;
                                *l0.word_masks.get_unchecked_mut(l0_idx) = wm;
                                let dst = l0.sets.get_unchecked_mut(l0_idx);
                                if KNOWN13 {
                                    dst.0[known13_base] = got.0[known13_base];
                                    dst.0[known13_base + 1] = got.0[known13_base + 1];
                                    dst.0[known13_base + 2] = got.0[known13_base + 2];
                                    dst.0[known13_base + 3] = got.0[known13_base + 3];
                                } else {
                                    *dst = got;
                                }
                            }
                            if common_w != 0 {
                                let hit = if KNOWN13 {
                                    set_intersects_4(&got, target, known13_base)
                                } else if common_w.count_ones() >= 5 {
                                    set_intersects(&got, target)
                                } else {
                                    set_intersects_mask(&got, target, common_w)
                                };
                                if hit {
                                    return true;
                                }
                            }
                            if ACCUM {
                                if KNOWN13 {
                                    set_or_into_4(acc, &got, known13_base);
                                } else if wm.count_ones() >= 6 {
                                    set_or_into(acc, &got);
                                } else {
                                    set_or_into_mask(acc, &got, wm);
                                }
                                *acc_wm |= wm;
                            }
                            return false;
                        }
                    }
                }
            }
        }
        let (set, wm) = Self::compute_and_store_miss_w::<W>(tab, idx, key, fac, sl, high);
        // SAFETY: `l0_idx < L0_SPLIT_LEN`.
        unsafe {
            *l0.keys.get_unchecked_mut(l0_idx) = key;
            *l0.word_masks.get_unchecked_mut(l0_idx) = wm;
            if wm != 0 {
                let dst = l0.sets.get_unchecked_mut(l0_idx);
                if KNOWN13 {
                    dst.0[known13_base] = set.0[known13_base];
                    dst.0[known13_base + 1] = set.0[known13_base + 1];
                    dst.0[known13_base + 2] = set.0[known13_base + 2];
                    dst.0[known13_base + 3] = set.0[known13_base + 3];
                } else {
                    *dst = set;
                }
            }
        }
        if wm == 0 {
            return false;
        }
        let common_w = wm & target_mask;
        if common_w != 0 {
            let hit = if KNOWN13 {
                set_intersects_4(&set, target, known13_base)
            } else if common_w.count_ones() >= 5 {
                set_intersects(&set, target)
            } else {
                set_intersects_mask(&set, target, common_w)
            };
            if hit {
                return true;
            }
        }
        if ACCUM {
            if KNOWN13 {
                set_or_into_4(acc, &set, known13_base);
            } else if wm.count_ones() >= 6 {
                set_or_into(acc, &set);
            } else {
                set_or_into_mask(acc, &set, wm);
            }
            *acc_wm |= wm;
        }
        false
    }
}

const L0_SPLIT_BITS: usize = 9;
const L0_SPLIT_LEN: usize = 1usize << L0_SPLIT_BITS;
const L0_SPLIT_SHIFT: u32 = (64 - L0_SPLIT_BITS) as u32;

/// Thread-local non-atomic SoA L0 `SplitCache` (4 KiB keys + 1 KiB word masks in L1d + 64 KiB
/// sets in L2 per half).
struct L0SplitTable {
    keys: Box<[u64]>,
    word_masks: Box<[u16]>,
    sets: Box<[LocalSet]>,
}

impl L0SplitTable {
    fn new() -> Self {
        Self {
            keys: vec![u64::MAX; L0_SPLIT_LEN].into_boxed_slice(),
            word_masks: vec![0u16; L0_SPLIT_LEN].into_boxed_slice(),
            sets: vec![LocalSet::ZERO; L0_SPLIT_LEN].into_boxed_slice(),
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
union SplitU33Masks {
    wide: [u64; 4],
    narrow: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SplitU33Entry {
    u33: SplitU33Masks,
    u33_any: u64,
    ov13_x4: u8,
    ov23: u8,
}

#[derive(Clone, Copy)]
struct SplitU12Plan {
    p22_ov: [u64; 4],
    p22_any: u64,
    any_r22: u64,
    p22: u16,
    start: u16,
    len: u16,
    ov12: u8,
}

#[derive(Default)]
struct SplitU33Cache {
    ctx: u64,
    plans: Vec<SplitU12Plan>,
    entries: Vec<SplitU33Entry>,
}

/// Self-keyed worker-local per-side union cache covering all `cand_half in 0..128` (`W <= 14`)
/// and overlaps `v in 0..4` (O29c). Resetting on key change takes 8 `u64` stores.
struct SplitSideCache {
    key: u64,
    ready: [[u64; 2]; 4],
    word_masks: [[u16; 128]; 4],
    unions: Box<[[LocalSet; 128]; 4]>,
}

impl SplitSideCache {
    fn new() -> Self {
        Self {
            key: u64::MAX,
            ready: [[0u64; 2]; 4],
            word_masks: [[0u16; 128]; 4],
            unions: Box::new([[LocalSet::ZERO; 128]; 4]),
        }
    }

    #[inline(always)]
    fn sync_key(&mut self, key: u64) {
        if self.key != key {
            self.key = key;
            self.ready = [[0u64; 2]; 4];
        }
    }

    #[inline(always)]
    fn is_ready(&self, v: usize, cand_half: usize) -> bool {
        debug_assert!(v < 4 && cand_half < 128);
        // SAFETY: `v < 4`, `cand_half < 128`.
        let word = unsafe { *self.ready.get_unchecked(v).get_unchecked(cand_half >> 6) };
        ((word >> (cand_half & 63)) & 1) != 0
    }

    #[inline(always)]
    fn store(
        &mut self,
        v: usize,
        cand_half: usize,
        set: &LocalSet,
        wm: u16,
        known13: bool,
        known13_base: usize,
    ) {
        debug_assert!(v < 4 && cand_half < 128);
        // SAFETY: `v < 4`, `cand_half < 128`.
        unsafe {
            *self
                .ready
                .get_unchecked_mut(v)
                .get_unchecked_mut(cand_half >> 6) |= 1u64 << (cand_half & 63);
            *self
                .word_masks
                .get_unchecked_mut(v)
                .get_unchecked_mut(cand_half) = wm;
            if wm != 0 {
                let dst = self
                    .unions
                    .get_unchecked_mut(v)
                    .get_unchecked_mut(cand_half);
                if known13 {
                    dst.0[known13_base] = set.0[known13_base];
                    dst.0[known13_base + 1] = set.0[known13_base + 1];
                    dst.0[known13_base + 2] = set.0[known13_base + 2];
                    dst.0[known13_base + 3] = set.0[known13_base + 3];
                } else {
                    *dst = *set;
                }
            }
        }
    }
}

/// 8-bit -> 8x16-bit lane mask (`0x0000`/`0xFFFF` per lane), split into the low four lanes
/// (`bits 0..3`) and high four lanes (`bits 4..7`) for the packed `U33` outer-product expansion.
const EXPAND8_U16_MASK: [[u64; 2]; 256] = {
    let mut table = [[0u64; 2]; 256];
    let mut b = 0usize;
    while b < 256 {
        let mut lo = 0u64;
        let mut hi = 0u64;
        let mut i = 0usize;
        while i < 4 {
            if ((b >> i) & 1) != 0 {
                lo |= 0xFFFFu64 << (16 * i);
            }
            if ((b >> (i + 4)) & 1) != 0 {
                hi |= 0xFFFFu64 << (16 * i);
            }
            i += 1;
        }
        table[b] = [lo, hi];
        b += 1;
    }
    table
};

/// Expand the four 16-bit lanes of `ml_pk` x `mh_pk` into a packed 16x16 bitmatrix:
/// each lane `k` contributes `ml_lane x mh_lane` (a 16x16 outer product) ORed into the result.
#[inline(always)]
fn expand_outer_u16(ml_pk: u64, mh_pk: u64) -> [u64; 4] {
    let k = 0x0001_0001_0001_0001u64;
    let mut out = [0u64; 4];

    let rep0 = (ml_pk & 0xFFFF).wrapping_mul(k);
    let h0 = (mh_pk & 0xFFFF) as usize;
    // SAFETY: `h0 & 0xFF < 256` and `h0 >> 8 <= 0xFF < 256`.
    let (l0, u0) = unsafe {
        (
            *EXPAND8_U16_MASK.get_unchecked(h0 & 0xFF),
            *EXPAND8_U16_MASK.get_unchecked(h0 >> 8),
        )
    };
    out[0] = rep0 & l0[0];
    out[1] = rep0 & l0[1];
    out[2] = rep0 & u0[0];
    out[3] = rep0 & u0[1];

    let rep1 = ((ml_pk >> 16) & 0xFFFF).wrapping_mul(k);
    let h1 = ((mh_pk >> 16) & 0xFFFF) as usize;
    // SAFETY: `h1 & 0xFF < 256` and `h1 >> 8 <= 0xFF < 256`.
    let (l1, u1) = unsafe {
        (
            *EXPAND8_U16_MASK.get_unchecked(h1 & 0xFF),
            *EXPAND8_U16_MASK.get_unchecked(h1 >> 8),
        )
    };
    out[0] |= rep1 & l1[0];
    out[1] |= rep1 & l1[1];
    out[2] |= rep1 & u1[0];
    out[3] |= rep1 & u1[1];

    let rep2 = ((ml_pk >> 32) & 0xFFFF).wrapping_mul(k);
    let h2 = ((mh_pk >> 32) & 0xFFFF) as usize;
    // SAFETY: `h2 & 0xFF < 256` and `h2 >> 8 <= 0xFF < 256`.
    let (l2, u2) = unsafe {
        (
            *EXPAND8_U16_MASK.get_unchecked(h2 & 0xFF),
            *EXPAND8_U16_MASK.get_unchecked(h2 >> 8),
        )
    };
    out[0] |= rep2 & l2[0];
    out[1] |= rep2 & l2[1];
    out[2] |= rep2 & u2[0];
    out[3] |= rep2 & u2[1];

    let rep3 = ((ml_pk >> 48) & 0xFFFF).wrapping_mul(k);
    let h3 = ((mh_pk >> 48) & 0xFFFF) as usize;
    // SAFETY: `h3 & 0xFF < 256` and `h3 >> 8 <= 0xFF < 256`.
    let (l3, u3) = unsafe {
        (
            *EXPAND8_U16_MASK.get_unchecked(h3 & 0xFF),
            *EXPAND8_U16_MASK.get_unchecked(h3 >> 8),
        )
    };
    out[0] |= rep3 & l3[0];
    out[1] |= rep3 & l3[1];
    out[2] |= rep3 & u3[0];
    out[3] |= rep3 & u3[1];

    out
}

/// Test whether the packed 16x16 bitmatrix `u` intersects `b_l x b_h` (with `b_l` replicated
/// across the four 16-bit lanes in `b_l_rep`).
#[inline(always)]
fn intersects_outer_u16(u0: u64, u1: u64, u2: u64, u3: u64, b_l_rep: u64, b_h: u16) -> bool {
    let h = usize::from(b_h);
    // SAFETY: `h & 0xFF < 256` and `h >> 8 <= 0xFF < 256`.
    let (lo, hi) = unsafe {
        (
            *EXPAND8_U16_MASK.get_unchecked(h & 0xFF),
            *EXPAND8_U16_MASK.get_unchecked(h >> 8),
        )
    };
    let acc = (u0 & lo[0]) | (u1 & lo[1]) | (u2 & hi[0]) | (u3 & hi[1]);
    (acc & b_l_rep) != 0
}

/// One `(mh, ml)` outer-product rectangle of a per-`i12` `U33` union (`next` links the i12 list).
#[derive(Clone, Copy)]
struct U33Rect {
    mh: u64,
    ml: u32,
    next: u32,
}

/// Per-`i12` hoisted `p22` pair indices, lane masks, and union filters (fixed per level).
#[derive(Clone, Copy, Default)]
struct P22Info {
    any_h: u64,
    any_l: u32,
    p22l: u16,
    p22h: u16,
    l_ov: [u32; 4],
    h_ov: [u64; 4],
}

struct LookaheadLevel {
    built0: bool,
    built1: bool,
    built_cache: bool,
    cache_empty: bool,
    row13_known: bool,
    list12_use_filt: bool,
    row_a1: u16,
    row_a2: u16,
    row_b1: u16,
    row_b2: u16,
    row_c1: u16,
    row_c2: u16,
    /// Pre-shifted `W = 7` Kronecker half-pair bases for `(row_a1, row_a2)` (`p_l << 3`,
    /// `p_h << 4`), fixed across sibling candidates.
    bk_l_base: usize,
    bk_h_base: usize,
    /// `table_mask(row_a1, row_a2)` bitset cached per level for `W = 7`; a candidate whose bit
    /// is clear has an empty bucket (skip the Kronecker lookup entirely).
    w7_t11: [u64; 2],
    /// High-water marks eliminating per-level `memset` on `tables22_pair`, `tables23_pair`,
    /// `done_i13`, `u33_nonempty_h`, `u33_nonempty_l`.
    init_i12: u16,
    init_i13: u16,
    last_hit_i12: u16,
    unmerged_i12: u16,
    table11_fac: u32,
    table11_pair: *const u8,
    cache_table11_fac: u32,
    cache_table11_pair: *const u8,
    cache_id12: u64,
    cache_id13: u64,
    cache_rows_key: i32,
    list12_pair: (*const u8, usize),
    list13_pair: (*const u8, usize),
    list12: Vec<u16>,
    list13: Vec<u16>,
    /// Per-`i12` `(low_ov16, high_ov16)` masks and packed `(p22l | p22h << 16)` pair indices for
    /// the packed `U33` path (precomputed once per level in `built1`).
    list12_p22_pk: Vec<[u64; 2]>,
    list12_p22_base: Vec<u32>,
    tables22_pair: Vec<*const u8>,
    /// Per-level cached `table_mask(row_b2, row12)` for `W <= 8`, flat with stride
    /// `pair_mask_u64s(width)` (`1` `u64` per `i12` at `W = 6`, `2` at `W = 7`).
    t22_masks_pair: Vec<u64>,
    t22_ready: [u64; 4],
    tables23_pair: Vec<*const u8>,
    u33_bits: Vec<u64>,
    u33_rects: Vec<U33Rect>,
    u33_rect_head: Vec<u32>,
    p22_info: Vec<P22Info>,
    u33_nonempty_h: Vec<u64>,
    u33_nonempty_l: Vec<u64>,
    done_i13: Vec<u16>,
    list12_filt_u8: Vec<u8>,
    t23_masks_pair: Vec<u64>,
    valid11_pair: [u64; 4],
    dead11_pair: [u64; 4],
    mask12_bits: [u64; 4],
}

impl Default for LookaheadLevel {
    fn default() -> Self {
        Self {
            built0: false,
            built1: false,
            built_cache: false,
            cache_empty: false,
            row13_known: false,
            list12_use_filt: false,
            row_a1: 0,
            row_a2: 0,
            row_b1: 0,
            row_b2: 0,
            row_c1: 0,
            row_c2: 0,
            bk_l_base: 0,
            bk_h_base: 0,
            w7_t11: [0u64; 2],
            init_i12: 0,
            init_i13: 0,
            last_hit_i12: 0,
            unmerged_i12: 0,
            table11_fac: 0,
            table11_pair: ptr::null(),
            cache_table11_fac: 0,
            cache_table11_pair: ptr::null(),
            cache_id12: 0,
            cache_id13: 0,
            cache_rows_key: 0,
            list12_pair: (ptr::null(), 0),
            list13_pair: (ptr::null(), 0),
            list12: Vec::new(),
            list13: Vec::new(),
            list12_p22_pk: Vec::new(),
            list12_p22_base: Vec::new(),
            tables22_pair: Vec::new(),
            t22_masks_pair: Vec::new(),
            t22_ready: [0u64; 4],
            tables23_pair: Vec::new(),
            u33_bits: Vec::new(),
            u33_rects: Vec::new(),
            u33_rect_head: Vec::new(),
            p22_info: Vec::new(),
            u33_nonempty_h: Vec::new(),
            u33_nonempty_l: Vec::new(),
            done_i13: Vec::new(),
            list12_filt_u8: Vec::new(),
            t23_masks_pair: Vec::new(),
            valid11_pair: [0u64; 4],
            dead11_pair: [0u64; 4],
            mask12_bits: [0u64; 4],
        }
    }
}

// SAFETY: `LookaheadLevel` is owned exclusively by a single `WorkerScratch` (never shared across
// threads); its raw pointers only point into the immutable `PairTables` arena.
unsafe impl Send for LookaheadLevel {}

/// Zero-copy split-mode level cache (~144 B vs ~1,136 B, O13).
/// Stores pointers into immutable `FactoredTables::{low_half_rows, high_half_rows}` plus inline
/// `single13_l/h: u8` for `known13` (avoiding any self-referential pointer).
struct SplitLevel {
    built: bool,
    lists_built: bool,
    empty: bool,
    known13: bool,
    single13_l: u8,
    single13_h: u8,
    low_a: usize,
    high_a: usize,
    low_mask_ptr: *const u8,
    high_mask_ptr: *const u8,
    ctx_l: u64,
    ctx_h: u64,
    ctx_l_prefix: u64,
    ctx_h_prefix: u64,
    b2_l: usize,
    c2_l: usize,
    b2_h: usize,
    c2_h: usize,
    list12_l: (*const u8, usize),
    list12_h: (*const u8, usize),
    list13_l: (*const u8, usize),
    list13_h: (*const u8, usize),
    u33_cache: [SplitU33Cache; 2],
}

// SAFETY: `SplitLevel` is thread-local inside `WorkerScratch`; raw pointers only reference
// immutable `FactoredTables` buffers that outlive the search.
unsafe impl Send for SplitLevel {}

impl Default for SplitLevel {
    fn default() -> Self {
        Self {
            built: false,
            lists_built: false,
            empty: false,
            known13: false,
            single13_l: 0,
            single13_h: 0,
            low_a: 0,
            high_a: 0,
            low_mask_ptr: ptr::null(),
            high_mask_ptr: ptr::null(),
            ctx_l: 0,
            ctx_h: 0,
            ctx_l_prefix: 0,
            ctx_h_prefix: 0,
            b2_l: 0,
            c2_l: 0,
            b2_h: 0,
            c2_h: 0,
            list12_l: (ptr::null(), 0),
            list12_h: (ptr::null(), 0),
            list13_l: (ptr::null(), 0),
            list13_h: (ptr::null(), 0),
            u33_cache: [
                SplitU33Cache {
                    ctx: u64::MAX,
                    plans: Vec::new(),
                    entries: Vec::new(),
                },
                SplitU33Cache {
                    ctx: u64::MAX,
                    plans: Vec::new(),
                    entries: Vec::new(),
                },
            ],
        }
    }
}

impl SplitLevel {
    #[inline(always)]
    fn list12_slice<const HIGH: bool>(&self) -> &[u8] {
        let (p, len) = if HIGH { self.list12_h } else { self.list12_l };
        if len == 0 {
            &[]
        } else {
            // SAFETY: `p..p + len` points into immutable `FactoredTables` half-row buffers.
            unsafe { std::slice::from_raw_parts(p, len) }
        }
    }

    #[inline(always)]
    fn list13_slice<const HIGH: bool>(&self) -> &[u8] {
        if self.known13 {
            if HIGH {
                std::slice::from_ref(&self.single13_h)
            } else {
                std::slice::from_ref(&self.single13_l)
            }
        } else {
            let (p, len) = if HIGH { self.list13_h } else { self.list13_l };
            if len == 0 {
                &[]
            } else {
                // SAFETY: `p..p + len` points into immutable `FactoredTables` half-row buffers.
                unsafe { std::slice::from_raw_parts(p, len) }
            }
        }
    }
}

#[repr(align(128))]
pub struct WorkerScratch {
    pub build_scratch: BuildScratch,
    decode_cap: usize,
    la_levels: Vec<LookaheadLevel>,
    split_levels: Vec<SplitLevel>,
    #[cfg(feature = "la-verify")]
    ref_decode: [Vec<u16>; 5],
    la_decode11: Vec<u16>,
    la_decode22: Vec<u16>,
    la_decode23: Vec<u16>,
    la_lists22_pair: Vec<(*const u8, usize)>,
    split_side_caches: Vec<Option<Box<[SplitSideCache; 2]>>>,
    l0_split: Option<[L0SplitTable; 2]>,
    hybrid_use_split: bool,
    pub level_decode_bufs: Vec<Box<[u16]>>,
    pub cache: super::sys::AlignedBuf<CacheEntry>,
    pub cache_mask: usize,
    pub cache_enabled: bool,
}

// SAFETY: `WorkerScratch` is owned by one worker thread at a time; raw pointers inside only
// reference the immutable `PairTables` arena.
unsafe impl Send for WorkerScratch {}

impl WorkerScratch {
    pub fn new(
        width: usize,
        hdr_words: usize,
        decode_cap: usize,
        cache_size: usize,
        cache_enabled: bool,
        use_factored: bool,
    ) -> Self {
        let cache = if cache_enabled {
            super::sys::AlignedBuf::new_zeroed_4k(cache_size)
        } else {
            super::sys::AlignedBuf::new_zeroed(0)
        };
        let need_fac_decode = use_factored || width >= 10;
        let need_pair_lists = !use_factored && width >= 10;
        Self {
            build_scratch: BuildScratch::new(width, hdr_words),
            decode_cap,
            la_levels: Vec::new(),
            split_levels: Vec::new(),
            #[cfg(feature = "la-verify")]
            ref_decode: std::array::from_fn(|_| vec![0u16; decode_cap]),
            la_decode11: if need_fac_decode {
                vec![0u16; decode_cap]
            } else {
                Vec::new()
            },
            la_decode22: if need_fac_decode {
                vec![0u16; decode_cap]
            } else {
                Vec::new()
            },
            la_decode23: if need_fac_decode {
                vec![0u16; decode_cap]
            } else {
                Vec::new()
            },
            la_lists22_pair: if need_pair_lists {
                vec![(ptr::null(), 0usize); decode_cap]
            } else {
                Vec::new()
            },
            split_side_caches: Vec::new(),
            l0_split: None,
            hybrid_use_split: false,
            level_decode_bufs: Vec::new(),
            cache,
            cache_mask: cache_size.saturating_sub(1),
            cache_enabled,
        }
    }

    #[inline]
    pub fn ensure_decode_bufs(&mut self, stack_len: usize) {
        if self.level_decode_bufs.len() < stack_len {
            let cap = self.decode_cap;
            self.level_decode_bufs
                .resize_with(stack_len, || vec![0u16; cap].into_boxed_slice());
        }
        if self.la_levels.len() < stack_len {
            self.la_levels
                .resize_with(stack_len, LookaheadLevel::default);
        }
    }

    pub fn level_decode_buf(&mut self, level: usize) -> &mut [u16] {
        if level >= self.level_decode_bufs.len() {
            let cap = self.decode_cap;
            self.level_decode_bufs
                .resize_with(level + 1, || vec![0u16; cap].into_boxed_slice());
        }
        &mut self.level_decode_bufs[level]
    }

    #[inline]
    pub fn forget_level(&mut self, level: usize) {
        if level < self.la_levels.len() {
            let lvl = &mut self.la_levels[level];
            lvl.built0 = false;
            lvl.built1 = false;
            lvl.built_cache = false;
        }
        if level < self.split_levels.len() {
            self.split_levels[level].built = false;
        }
    }

    #[inline]
    fn ensure_la_level(&mut self, level: usize) {
        if level >= self.la_levels.len() {
            let mut ncap = if self.la_levels.is_empty() {
                64
            } else {
                self.la_levels.len()
            };
            while ncap <= level {
                ncap *= 2;
            }
            self.la_levels.resize_with(ncap, LookaheadLevel::default);
        }
    }

    #[inline(always)]
    fn ensure_split_level(&mut self, level: usize) {
        if level >= self.split_levels.len() {
            self.grow_split_levels(level);
        }
    }

    #[cold]
    #[inline(never)]
    fn grow_split_levels(&mut self, level: usize) {
        let mut ncap = if self.split_levels.is_empty() {
            64
        } else {
            self.split_levels.len()
        };
        while ncap <= level {
            ncap *= 2;
        }
        self.split_levels.resize_with(ncap, SplitLevel::default);
        self.split_side_caches.resize_with(ncap, || None);
    }

    #[inline]
    fn cache_lookup(&mut self, id1: u64, id2: u64, id3: u64, rows_key: i32) -> i32 {
        if !self.cache_enabled {
            return 0;
        }
        let mut slot = id1
            .wrapping_add(17u64.wrapping_mul(id2))
            .wrapping_add(257u64.wrapping_mul(id3))
            .wrapping_add(513u64.wrapping_mul(u64::from(rows_key as u32)));
        slot ^= slot >> 16;
        slot = slot.wrapping_add(slot >> 15);
        let idx = (slot as usize) & self.cache_mask;
        let entry = &mut self.cache[idx];
        if entry.id1 == id1 && entry.id2 == id2 && entry.id3 == id3 && entry.rows_key == rows_key {
            return -2 + entry.r;
        }
        entry.id1 = id1;
        entry.id2 = id2;
        entry.id3 = id3;
        entry.rows_key = rows_key;
        idx as i32
    }

    #[inline]
    fn cache_store(&mut self, slot: i32, result: i32) {
        if self.cache_enabled {
            self.cache[slot as usize].r = result;
        }
    }
}

pub struct LookaheadConfig {
    pub lookahead_depth: i32,
    pub use_split_lookahead: i32,
    pub lookahead_budget: i64,
    pub use_cache: bool,
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn look_ahead_cone_w<const W: usize, const DEPTH: u8, const BUDGETED: bool>(
    tables: &Tables,
    phases: &Phases,
    budget: i64,
    scratch: &mut WorkerScratch,
    memusage: &AtomicI64,
    path_rows: &[Row],
    cand_row: usize,
    row_phase: usize,
) -> i32 {
    if phases.is_c3_phase(row_phase) {
        if tables.use_factored {
            look_ahead_c3_factored_w::<W, DEPTH, BUDGETED>(
                tables, phases, budget, scratch, path_rows, cand_row, row_phase,
            )
        } else {
            look_ahead_c3_pair_w::<W, DEPTH, BUDGETED, false>(
                tables, phases, budget, scratch, memusage, path_rows, cand_row, row_phase,
            )
        }
    } else if tables.use_factored {
        look_ahead_fast_factored_w::<W, DEPTH, BUDGETED>(
            tables, phases, budget, scratch, path_rows, cand_row, row_phase,
        )
    } else {
        look_ahead_fast_pair_w::<W, DEPTH, BUDGETED, false>(
            tables, phases, budget, scratch, memusage, path_rows, cand_row, row_phase, true,
        )
    }
}

/// Pair-only cone kernel with `PREBUILT` specialization (depth 1/2 and width-dispatched callers).
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn look_ahead_pair_cone_w<
    const W: usize,
    const DEPTH: u8,
    const BUDGETED: bool,
    const PREBUILT: bool,
>(
    tables: &Tables,
    phases: &Phases,
    budget: i64,
    scratch: &mut WorkerScratch,
    memusage: &AtomicI64,
    path_rows: &[Row],
    cand_row: usize,
    row_phase: usize,
) -> i32 {
    if phases.is_c3_phase(row_phase) {
        look_ahead_c3_pair_w::<W, DEPTH, BUDGETED, PREBUILT>(
            tables, phases, budget, scratch, memusage, path_rows, cand_row, row_phase,
        )
    } else {
        look_ahead_fast_pair_w::<W, DEPTH, BUDGETED, PREBUILT>(
            tables, phases, budget, scratch, memusage, path_rows, cand_row, row_phase, true,
        )
    }
}

/// Width/factored-dispatched cone kernel (`W = 4..=10` pair, `W = 6..=12` factored), so depth
/// 1/2 and hybrid-budgeted cone runs execute monomorphized loops instead of the `W = 0`
/// runtime-width kernels.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn look_ahead_cone_dispatch_w<const DEPTH: u8, const BUDGETED: bool, const PREBUILT: bool>(
    tables: &Tables,
    phases: &Phases,
    budget: i64,
    scratch: &mut WorkerScratch,
    memusage: &AtomicI64,
    path_rows: &[Row],
    cand_row: usize,
    row_phase: usize,
) -> i32 {
    if tables.use_factored {
        match tables.width {
            6 => look_ahead_cone_w::<6, DEPTH, BUDGETED>(
                tables, phases, budget, scratch, memusage, path_rows, cand_row, row_phase,
            ),
            7 => look_ahead_cone_w::<7, DEPTH, BUDGETED>(
                tables, phases, budget, scratch, memusage, path_rows, cand_row, row_phase,
            ),
            8 => look_ahead_cone_w::<8, DEPTH, BUDGETED>(
                tables, phases, budget, scratch, memusage, path_rows, cand_row, row_phase,
            ),
            9 => look_ahead_cone_w::<9, DEPTH, BUDGETED>(
                tables, phases, budget, scratch, memusage, path_rows, cand_row, row_phase,
            ),
            10 => look_ahead_cone_w::<10, DEPTH, BUDGETED>(
                tables, phases, budget, scratch, memusage, path_rows, cand_row, row_phase,
            ),
            11 => look_ahead_cone_w::<11, DEPTH, BUDGETED>(
                tables, phases, budget, scratch, memusage, path_rows, cand_row, row_phase,
            ),
            12 => look_ahead_cone_w::<12, DEPTH, BUDGETED>(
                tables, phases, budget, scratch, memusage, path_rows, cand_row, row_phase,
            ),
            _ => look_ahead_cone_w::<0, DEPTH, BUDGETED>(
                tables, phases, budget, scratch, memusage, path_rows, cand_row, row_phase,
            ),
        }
    } else {
        match tables.width {
            4 => look_ahead_pair_cone_w::<4, DEPTH, BUDGETED, PREBUILT>(
                tables, phases, budget, scratch, memusage, path_rows, cand_row, row_phase,
            ),
            5 => look_ahead_pair_cone_w::<5, DEPTH, BUDGETED, PREBUILT>(
                tables, phases, budget, scratch, memusage, path_rows, cand_row, row_phase,
            ),
            6 => look_ahead_pair_cone_w::<6, DEPTH, BUDGETED, PREBUILT>(
                tables, phases, budget, scratch, memusage, path_rows, cand_row, row_phase,
            ),
            7 => look_ahead_pair_cone_w::<7, DEPTH, BUDGETED, PREBUILT>(
                tables, phases, budget, scratch, memusage, path_rows, cand_row, row_phase,
            ),
            8 => look_ahead_pair_cone_w::<8, DEPTH, BUDGETED, PREBUILT>(
                tables, phases, budget, scratch, memusage, path_rows, cand_row, row_phase,
            ),
            9 => look_ahead_pair_cone_w::<9, DEPTH, BUDGETED, PREBUILT>(
                tables, phases, budget, scratch, memusage, path_rows, cand_row, row_phase,
            ),
            10 => look_ahead_pair_cone_w::<10, DEPTH, BUDGETED, PREBUILT>(
                tables, phases, budget, scratch, memusage, path_rows, cand_row, row_phase,
            ),
            _ => look_ahead_pair_cone_w::<0, DEPTH, BUDGETED, PREBUILT>(
                tables, phases, budget, scratch, memusage, path_rows, cand_row, row_phase,
            ),
        }
    }
}

/// Search-mode helper for depth-1/2 cone kernels, specialized by the search dispatch width/mode.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub fn look_ahead_cone_depth_w<const W: usize, const PREBUILT: bool, const FACTORED: bool>(
    depth: i32,
    tables: &Tables,
    phases: &Phases,
    scratch: &mut WorkerScratch,
    memusage: &AtomicI64,
    path_rows: &[Row],
    cand_row: usize,
    row_phase: usize,
) -> bool {
    match depth {
        1 => {
            if FACTORED {
                look_ahead_cone_w::<W, 1, false>(
                    tables, phases, -1, scratch, memusage, path_rows, cand_row, row_phase,
                ) != 0
            } else {
                look_ahead_pair_cone_w::<W, 1, false, PREBUILT>(
                    tables, phases, -1, scratch, memusage, path_rows, cand_row, row_phase,
                ) != 0
            }
        }
        2 => {
            if FACTORED {
                look_ahead_cone_w::<W, 2, false>(
                    tables, phases, -1, scratch, memusage, path_rows, cand_row, row_phase,
                ) != 0
            } else {
                look_ahead_pair_cone_w::<W, 2, false, PREBUILT>(
                    tables, phases, -1, scratch, memusage, path_rows, cand_row, row_phase,
                ) != 0
            }
        }
        _ => false,
    }
}

/// Fast depth-3 uncached dispatch used both by `look_ahead_cached` misses and fallback callers.
#[inline]
#[allow(clippy::too_many_arguments)]
fn look_ahead_depth3_uncached(
    tables: &Tables,
    phases: &Phases,
    la_cfg: &LookaheadConfig,
    split_cache: &SplitCache,
    scratch: &mut WorkerScratch,
    memusage: &AtomicI64,
    path_rows: &[Row],
    cand_row: usize,
    row_phase: usize,
) -> bool {
    match la_cfg.use_split_lookahead {
        1 => match tables.width {
            10 => look_ahead_split_inner_w::<10>(
                tables,
                phases,
                split_cache,
                scratch,
                path_rows,
                cand_row,
                row_phase,
                true,
            ),
            11 => look_ahead_split_inner_w::<11>(
                tables,
                phases,
                split_cache,
                scratch,
                path_rows,
                cand_row,
                row_phase,
                true,
            ),
            12 => look_ahead_split_inner_w::<12>(
                tables,
                phases,
                split_cache,
                scratch,
                path_rows,
                cand_row,
                row_phase,
                true,
            ),
            13 => look_ahead_split_inner_w::<13>(
                tables,
                phases,
                split_cache,
                scratch,
                path_rows,
                cand_row,
                row_phase,
                true,
            ),
            14 => look_ahead_split_inner_w::<14>(
                tables,
                phases,
                split_cache,
                scratch,
                path_rows,
                cand_row,
                row_phase,
                true,
            ),
            _ => look_ahead_split_inner_w::<0>(
                tables,
                phases,
                split_cache,
                scratch,
                path_rows,
                cand_row,
                row_phase,
                true,
            ),
        },
        2 => {
            if scratch.hybrid_use_split {
                return match tables.width {
                    10 => look_ahead_split_inner_w::<10>(
                        tables,
                        phases,
                        split_cache,
                        scratch,
                        path_rows,
                        cand_row,
                        row_phase,
                        true,
                    ),
                    11 => look_ahead_split_inner_w::<11>(
                        tables,
                        phases,
                        split_cache,
                        scratch,
                        path_rows,
                        cand_row,
                        row_phase,
                        true,
                    ),
                    12 => look_ahead_split_inner_w::<12>(
                        tables,
                        phases,
                        split_cache,
                        scratch,
                        path_rows,
                        cand_row,
                        row_phase,
                        true,
                    ),
                    13 => look_ahead_split_inner_w::<13>(
                        tables,
                        phases,
                        split_cache,
                        scratch,
                        path_rows,
                        cand_row,
                        row_phase,
                        true,
                    ),
                    14 => look_ahead_split_inner_w::<14>(
                        tables,
                        phases,
                        split_cache,
                        scratch,
                        path_rows,
                        cand_row,
                        row_phase,
                        true,
                    ),
                    _ => look_ahead_split_inner_w::<0>(
                        tables,
                        phases,
                        split_cache,
                        scratch,
                        path_rows,
                        cand_row,
                        row_phase,
                        true,
                    ),
                };
            }
            let r = look_ahead_cone_dispatch_w::<3, true, false>(
                tables,
                phases,
                la_cfg.lookahead_budget,
                scratch,
                memusage,
                path_rows,
                cand_row,
                row_phase,
            );
            if r >= 0 {
                r != 0
            } else {
                scratch.hybrid_use_split = true;
                match tables.width {
                    10 => look_ahead_split_inner_w::<10>(
                        tables,
                        phases,
                        split_cache,
                        scratch,
                        path_rows,
                        cand_row,
                        row_phase,
                        true,
                    ),
                    11 => look_ahead_split_inner_w::<11>(
                        tables,
                        phases,
                        split_cache,
                        scratch,
                        path_rows,
                        cand_row,
                        row_phase,
                        true,
                    ),
                    12 => look_ahead_split_inner_w::<12>(
                        tables,
                        phases,
                        split_cache,
                        scratch,
                        path_rows,
                        cand_row,
                        row_phase,
                        true,
                    ),
                    13 => look_ahead_split_inner_w::<13>(
                        tables,
                        phases,
                        split_cache,
                        scratch,
                        path_rows,
                        cand_row,
                        row_phase,
                        true,
                    ),
                    14 => look_ahead_split_inner_w::<14>(
                        tables,
                        phases,
                        split_cache,
                        scratch,
                        path_rows,
                        cand_row,
                        row_phase,
                        true,
                    ),
                    _ => look_ahead_split_inner_w::<0>(
                        tables,
                        phases,
                        split_cache,
                        scratch,
                        path_rows,
                        cand_row,
                        row_phase,
                        true,
                    ),
                }
            }
        }
        _ => {
            let r = if tables.use_factored {
                match tables.width {
                    6 => look_ahead_cone_w::<6, 3, false>(
                        tables, phases, -1, scratch, memusage, path_rows, cand_row, row_phase,
                    ),
                    7 => look_ahead_cone_w::<7, 3, false>(
                        tables, phases, -1, scratch, memusage, path_rows, cand_row, row_phase,
                    ),
                    8 => look_ahead_cone_w::<8, 3, false>(
                        tables, phases, -1, scratch, memusage, path_rows, cand_row, row_phase,
                    ),
                    9 => look_ahead_cone_w::<9, 3, false>(
                        tables, phases, -1, scratch, memusage, path_rows, cand_row, row_phase,
                    ),
                    10 => look_ahead_cone_w::<10, 3, false>(
                        tables, phases, -1, scratch, memusage, path_rows, cand_row, row_phase,
                    ),
                    11 => look_ahead_cone_w::<11, 3, false>(
                        tables, phases, -1, scratch, memusage, path_rows, cand_row, row_phase,
                    ),
                    12 => look_ahead_cone_w::<12, 3, false>(
                        tables, phases, -1, scratch, memusage, path_rows, cand_row, row_phase,
                    ),
                    _ => look_ahead_cone_w::<0, 3, false>(
                        tables, phases, -1, scratch, memusage, path_rows, cand_row, row_phase,
                    ),
                }
            } else {
                match tables.width {
                    4 => look_ahead_cone_w::<4, 3, false>(
                        tables, phases, -1, scratch, memusage, path_rows, cand_row, row_phase,
                    ),
                    5 => look_ahead_cone_w::<5, 3, false>(
                        tables, phases, -1, scratch, memusage, path_rows, cand_row, row_phase,
                    ),
                    6 => look_ahead_cone_w::<6, 3, false>(
                        tables, phases, -1, scratch, memusage, path_rows, cand_row, row_phase,
                    ),
                    7 => look_ahead_cone_w::<7, 3, false>(
                        tables, phases, -1, scratch, memusage, path_rows, cand_row, row_phase,
                    ),
                    8 => look_ahead_cone_w::<8, 3, false>(
                        tables, phases, -1, scratch, memusage, path_rows, cand_row, row_phase,
                    ),
                    9 => look_ahead_cone_w::<9, 3, false>(
                        tables, phases, -1, scratch, memusage, path_rows, cand_row, row_phase,
                    ),
                    10 => look_ahead_cone_w::<10, 3, false>(
                        tables, phases, -1, scratch, memusage, path_rows, cand_row, row_phase,
                    ),
                    _ => look_ahead_cone_w::<0, 3, false>(
                        tables, phases, -1, scratch, memusage, path_rows, cand_row, row_phase,
                    ),
                }
            };
            r != 0
        }
    }
}

#[inline(always)]
fn cached_pair_table_for_w<const W: usize, const PREBUILT: bool>(
    tables: &Tables,
    pt: &PairTables,
    row1: usize,
    row2: usize,
    scratch: &mut BuildScratch,
    memusage: &AtomicI64,
) -> *const u8 {
    if PREBUILT || pt.is_prebuilt_fast() {
        pt.table_for_p::<W, true>(
            row1,
            row2,
            &tables.rule_eval,
            &tables.row_order,
            scratch,
            memusage,
        )
    } else {
        pt.table_for_w::<W>(
            row1,
            row2,
            &tables.rule_eval,
            &tables.row_order,
            scratch,
            memusage,
        )
    }
}

/// Nonempty check + unique cache id for a `(row1, row2, row3)` pair lookup: header-mask bit
/// test (`table_mask_u64`) instead of `bucket_find`, and `(table_ptr, row3)` as the unique key.
#[inline(always)]
fn cached_pair_has_and_id(pt: &PairTables, ptr: *const u8, row: usize) -> (bool, u64) {
    // SAFETY: `ptr` is a valid table pointer from `pt` and `row < (1 << width)`, so
    // `row >> 6 < pt.mask_u64s`.
    let word = unsafe { pt.table_mask_u64(ptr, row >> 6) };
    let ok = ((word >> (row & 63)) & 1) != 0;
    let id = ((ptr as usize as u64) << 16) | (row as u64);
    (ok, id)
}

#[inline(always)]
fn cached_successor_id_and_nonempty_w<
    const W: usize,
    const PREBUILT: bool,
    const FACTORED: bool,
>(
    tables: &Tables,
    row1: usize,
    row2: usize,
    row3: usize,
    scratch: &mut BuildScratch,
    memusage: &AtomicI64,
) -> (bool, u64) {
    if FACTORED {
        tables.successor_id_and_nonempty(row1, row2, row3, scratch, memusage)
    } else {
        let pt = tables.pair.as_ref().expect("pair tables");
        let ptr = cached_pair_table_for_w::<W, PREBUILT>(tables, pt, row1, row2, scratch, memusage);
        cached_pair_has_and_id(pt, ptr, row3)
    }
}

/// Fast `-c` lookahead cache: caches level-invariant `(id12, id13, rows_key, table11)` per level,
/// probes `(id11, id12, id13, rows_key)` zero-copy, and computes misses using the fast depth-3
/// kernels instead of the 5-nested-loop reference.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn look_ahead_cached<const W: usize, const PREBUILT: bool, const FACTORED: bool>(
    tables: &Tables,
    phases: &Phases,
    la_cfg: &LookaheadConfig,
    split_cache: &SplitCache,
    scratch: &mut WorkerScratch,
    memusage: &AtomicI64,
    path_rows: &[Row],
    cand_row: usize,
    row_phase: usize,
) -> bool {
    let p = phases.period;
    let t = phases.triple_off[row_phase];
    let is_c3 = t == p;

    scratch.ensure_la_level(cand_row);
    if !scratch.la_levels[cand_row].built_cache {
        let f = phases.fwd_off[row_phase];
        let d = phases.double_off[row_phase];
        let row_a1 = usize::from(path_rows[cand_row - p - f]);
        let row_a2 = usize::from(path_rows[cand_row - f]);
        let row_b1 = usize::from(path_rows[cand_row - p - d]);
        let row_b2 = usize::from(path_rows[cand_row - d]);
        let row_c2 = usize::from(path_rows[cand_row - t]);

        let (cache_t11_fac, cache_t11_pair) = if FACTORED {
            let fac = tables.factored_ref();
            (fac.table_ref_w::<W>(row_a1, row_a2), ptr::null())
        } else {
            let pt = tables.pair.as_ref().expect("pair tables");
            let ptr = cached_pair_table_for_w::<W, PREBUILT>(
                tables,
                pt,
                row_a1,
                row_a2,
                &mut scratch.build_scratch,
                memusage,
            );
            (0u32, ptr)
        };

        let (ok12, id12) = cached_successor_id_and_nonempty_w::<W, PREBUILT, FACTORED>(
            tables,
            row_b1,
            row_b2,
            row_a2,
            &mut scratch.build_scratch,
            memusage,
        );
        let (ok13, id13) = if !ok12 {
            (false, 0u64)
        } else if is_c3 {
            (true, 0u64)
        } else if t > p {
            let only = path_rows[cand_row + p - t];
            (true, (1u64 << 63) | u64::from(only))
        } else {
            cached_successor_id_and_nonempty_w::<W, PREBUILT, FACTORED>(
                tables,
                usize::from(path_rows[cand_row - p - t]),
                row_c2,
                row_b2,
                &mut scratch.build_scratch,
                memusage,
            )
        };

        let rows_key = ((row_b2 as i32) << tables.width) + (row_c2 as i32);
        let lvl = &mut scratch.la_levels[cand_row];
        lvl.cache_table11_fac = cache_t11_fac;
        lvl.cache_table11_pair = cache_t11_pair;
        lvl.cache_id12 = id12;
        lvl.cache_id13 = id13;
        lvl.cache_rows_key = rows_key;
        lvl.cache_empty = !ok12 || !ok13;
        lvl.built_cache = true;
    }

    let (cache_empty, id12, id13_cached, rows_key, t11_fac, t11_pair) = {
        let lvl = &scratch.la_levels[cand_row];
        (
            lvl.cache_empty,
            lvl.cache_id12,
            lvl.cache_id13,
            lvl.cache_rows_key,
            lvl.cache_table11_fac,
            lvl.cache_table11_pair,
        )
    };
    if cache_empty {
        return false;
    }

    let cand = usize::from(path_rows[cand_row]);
    let (ok11, id11) = if FACTORED {
        let fac = tables.factored_ref();
        let id = ((u64::from(t11_fac) << 16) | (cand as u64)) + 1;
        (fac.has_row(t11_fac, cand), id)
    } else {
        let pt = tables.pair.as_ref().expect("pair tables");
        cached_pair_has_and_id(pt, t11_pair, cand)
    };
    if !ok11 {
        return false;
    }

    let id13 = if is_c3 {
        (1u64 << 63) | (cand as u64)
    } else {
        id13_cached
    };
    let cache_slot = scratch.cache_lookup(id11, id12, id13, rows_key);
    if cache_slot < 0 {
        return (cache_slot + 2) != 0;
    }

    let res = if !FACTORED && la_cfg.use_split_lookahead == 0 && W != 0 && W <= U8_MAX_WIDTH {
        look_ahead_pair_w::<W, PREBUILT>(
            tables, phases, scratch, memusage, path_rows, cand_row, row_phase, true,
        )
    } else {
        look_ahead_depth3_uncached(
            tables,
            phases,
            la_cfg,
            split_cache,
            scratch,
            memusage,
            path_rows,
            cand_row,
            row_phase,
        )
    };
    scratch.cache_store(cache_slot, i32::from(res));
    res
}

#[inline]
#[expect(
    clippy::too_many_arguments,
    reason = "matches C lookAhead hot-path signature without extra indirection"
)]
pub fn look_ahead(
    tables: &Tables,
    phases: &Phases,
    la_cfg: &LookaheadConfig,
    split_cache: &SplitCache,
    scratch: &mut WorkerScratch,
    memusage: &AtomicI64,
    path_rows: &[Row],
    cand_row: usize,
    row_phase: usize,
) -> bool {
    let res = if la_cfg.use_cache {
        if tables.use_factored {
            look_ahead_cached::<0, false, true>(
                tables,
                phases,
                la_cfg,
                split_cache,
                scratch,
                memusage,
                path_rows,
                cand_row,
                row_phase,
            )
        } else {
            look_ahead_cached::<0, false, false>(
                tables,
                phases,
                la_cfg,
                split_cache,
                scratch,
                memusage,
                path_rows,
                cand_row,
                row_phase,
            )
        }
    } else {
        match la_cfg.lookahead_depth {
            1 => {
                look_ahead_cone_dispatch_w::<1, false, false>(
                    tables, phases, -1, scratch, memusage, path_rows, cand_row, row_phase,
                ) != 0
            }
            2 => {
                look_ahead_cone_dispatch_w::<2, false, false>(
                    tables, phases, -1, scratch, memusage, path_rows, cand_row, row_phase,
                ) != 0
            }
            _ => look_ahead_depth3_uncached(
                tables,
                phases,
                la_cfg,
                split_cache,
                scratch,
                memusage,
                path_rows,
                cand_row,
                row_phase,
            ),
        }
    };
    #[cfg(feature = "la-verify")]
    {
        let verify_depth = if la_cfg.use_cache {
            3
        } else {
            la_cfg.lookahead_depth
        };
        let expected = look_ahead_reference_oracle(
            tables,
            phases,
            verify_depth,
            scratch,
            memusage,
            path_rows,
            cand_row,
            row_phase,
        );
        assert_eq!(
            res, expected,
            "la-verify mismatch: depth={verify_depth} cand_row={cand_row} row_phase={row_phase} cand={} split={} factored={} cache={} fast={res} ref={expected}",
            path_rows[cand_row], la_cfg.use_split_lookahead, tables.use_factored, la_cfg.use_cache,
        );
    }
    res
}

/// Uncached reference lookahead oracle for `--features la-verify` covering depths 1, 2, and 3.
/// Never reads or writes `scratch.cache`.
#[cfg(feature = "la-verify")]
#[allow(clippy::too_many_arguments)]
fn look_ahead_reference_oracle(
    tables: &Tables,
    phases: &Phases,
    depth: i32,
    scratch: &mut WorkerScratch,
    memusage: &AtomicI64,
    path_rows: &[Row],
    cand_row: usize,
    row_phase: usize,
) -> bool {
    let p = phases.period;
    let f = phases.fwd_off[row_phase];
    let d = phases.double_off[row_phase];
    let t = phases.triple_off[row_phase];

    let (len11, _) = tables.fill_successors_with_id(
        usize::from(path_rows[cand_row - p - f]),
        usize::from(path_rows[cand_row - f]),
        usize::from(path_rows[cand_row]),
        &mut scratch.ref_decode[0],
        &mut scratch.build_scratch,
        memusage,
    );
    if len11 == 0 {
        return false;
    }

    let (len12, _) = tables.fill_successors_with_id(
        usize::from(path_rows[cand_row - p - d]),
        usize::from(path_rows[cand_row - d]),
        usize::from(path_rows[cand_row - f]),
        &mut scratch.ref_decode[1],
        &mut scratch.build_scratch,
        memusage,
    );
    if len12 == 0 {
        return false;
    }

    let len13 = if depth == 1 {
        0usize
    } else if t >= p {
        scratch.ref_decode[2][0] = path_rows[cand_row + p - t];
        1usize
    } else {
        tables
            .fill_successors_with_id(
                usize::from(path_rows[cand_row - p - t]),
                usize::from(path_rows[cand_row - t]),
                usize::from(path_rows[cand_row - d]),
                &mut scratch.ref_decode[2],
                &mut scratch.build_scratch,
                memusage,
            )
            .0
    };
    if depth >= 2 && len13 == 0 {
        return false;
    }

    let row_b2 = usize::from(path_rows[cand_row - d]);
    let row_c2 = usize::from(path_rows[cand_row - t]);

    for i11 in 0..len11 {
        let row11 = usize::from(scratch.ref_decode[0][i11]);
        for i12 in 0..len12 {
            let row12 = usize::from(scratch.ref_decode[1][i12]);
            let len22 = tables.fill_successors(
                row_b2,
                row12,
                row11,
                &mut scratch.ref_decode[3],
                &mut scratch.build_scratch,
                memusage,
            );
            if len22 == 0 {
                continue;
            }
            if depth == 1 {
                return true;
            }
            for i13 in 0..len13 {
                let row13 = usize::from(scratch.ref_decode[2][i13]);
                let len23 = tables.fill_successors(
                    row_c2,
                    row13,
                    row12,
                    &mut scratch.ref_decode[4],
                    &mut scratch.build_scratch,
                    memusage,
                );
                if len23 == 0 {
                    continue;
                }
                if depth == 2 {
                    return true;
                }
                for i23 in 0..len23 {
                    let row23 = usize::from(scratch.ref_decode[4][i23]);
                    if tables.use_factored {
                        let fac = tables.factored_ref();
                        let t33 = fac.table_ref(row13, row23);
                        for &r22 in scratch.ref_decode[3].iter().take(len22) {
                            if fac.has_row(t33, usize::from(r22)) {
                                return true;
                            }
                        }
                    } else {
                        let pt = tables.pair.as_ref().expect("pair tables");
                        let t33 = pt.table_for(
                            row13,
                            row23,
                            &tables.rule_eval,
                            &tables.row_order,
                            &mut scratch.build_scratch,
                            memusage,
                        );
                        for &r22 in scratch.ref_decode[3].iter().take(len22) {
                            // SAFETY: `t33` came from `pt.table_for` and decoded rows are `< (1 << width)`.
                            if unsafe { pt.has_row(t33, usize::from(r22)) } {
                                return true;
                            }
                        }
                    }
                }
            }
        }
    }

    false
}

/// Return a zero-copy slice pointer into immutable `FactoredTables` half-row storage.
/// Guards on `mask != 0` before `u8` 256-wrap decode.
#[inline(always)]
fn half_bucket_ptr(rows_base: &[u8], offs: &[u8], mask: u8, result: usize) -> (*const u8, usize) {
    if mask == 0 {
        return (ptr::null(), 0);
    }
    let s_u8 = offs[result << 2];
    let e_u8 = offs[(result << 2) + 4];
    let start = usize::from(s_u8);
    let len = fac_wrap_len(s_u8, e_u8);
    // SAFETY: `start + len <= rows_base.len()` guaranteed by `mask != 0`.
    (unsafe { rows_base.as_ptr().add(start) }, len)
}

/// Exact 128-bit `bucket_mask(row_b2, row12, r11)` for `W = 7`.
///
/// Uses the prebuilt L1d/L2-resident Kronecker half-tables when available; otherwise falls back
/// to decoding the (non-empty) bucket of `table22`.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn w7_bucket_mask_bases(
    pt: &PairTables,
    p_l3: usize,
    p_h4: usize,
    r11: usize,
    table22: *const u8,
    word_idx: usize,
    mask_word: u64,
    fast_bk: bool,
) -> (u64, u64) {
    if fast_bk {
        pt.kronecker_bkmask_w7_bases(p_l3, p_h4, r11)
    } else {
        // SAFETY: Caller guarantees `table22` is a valid `W = 7` table pointer and bit
        // `r11 & 63` is set in `mask_word`.
        let l22 = unsafe { pt.bucket_entries_u8_nonempty_w7(table22, r11, word_idx, mask_word) };
        let mut m0 = 0u64;
        let mut m1 = 0u64;
        for &r22 in l22 {
            let bit = 1u64 << (r22 & 63);
            let hi = 0u64.wrapping_sub(u64::from(r22 >> 6));
            m0 |= bit & !hi;
            m1 |= bit & hi;
        }
        (m0, m1)
    }
}

/// `const W, PREBUILT`-specialized depth-3 unbudgeted pair-table lookahead entrypoint (O4, O31a/c).
/// When `lvl.built1` is true (`W <= 8`), decodes `mask11` once, checks `valid11_pair`/`dead11_pair`
/// inline, and passes the stripped `active_mask11` directly to the slim `look_ahead_pair_built1_w`.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub fn look_ahead_pair_w<const W: usize, const PREBUILT: bool>(
    tables: &Tables,
    phases: &Phases,
    scratch: &mut WorkerScratch,
    memusage: &AtomicI64,
    path_rows: &[Row],
    cand_row: usize,
    row_phase: usize,
    has_more_siblings: bool,
) -> bool {
    let res = if phases.is_c3_phase(row_phase) {
        look_ahead_c3_pair_w::<W, 3, false, PREBUILT>(
            tables, phases, -1, scratch, memusage, path_rows, cand_row, row_phase,
        ) != 0
    } else if W != 0 && W <= U8_MAX_WIDTH && cand_row < scratch.la_levels.len() {
        // SAFETY: `cand_row < scratch.la_levels.len()`.
        let lvl = unsafe { scratch.la_levels.get_unchecked(cand_row) };
        if lvl.built1 {
            let pt = tables.pair.as_ref().expect("pair tables");
            // SAFETY: `cand_row < path_rows.len()`, `lvl.table11_pair` is valid, `cand < (1 << W)`.
            unsafe {
                let cand = usize::from(*path_rows.get_unchecked(cand_row));
                let t11 = lvl.table11_pair;
                if W <= 6 {
                    let row_a1 = usize::from(lvl.row_a1);
                    let row_a2 = usize::from(lvl.row_a2);
                    let m0 = if W <= EXT33_MAX_WIDTH && (PREBUILT || pt.is_prebuilt()) {
                        pt.bucket_mask_flat_w::<W>(row_a1, row_a2, cand)
                    } else {
                        pt.bucket_mask_u64_w::<W>(t11, cand)
                    };
                    if m0 == 0 {
                        false
                    } else if (m0 & lvl.valid11_pair[0]) != 0 {
                        true
                    } else {
                        let active0 = m0 & !lvl.dead11_pair[0];
                        if active0 == 0 || lvl.unmerged_i12 == 0 {
                            false
                        } else {
                            look_ahead_pair_built1_w::<W, PREBUILT>(
                                tables,
                                scratch,
                                memusage,
                                cand_row,
                                [active0, 0, 0, 0],
                                has_more_siblings,
                            )
                        }
                    }
                } else if W == 7 {
                    let (m0, m1) = if PREBUILT || pt.has_w7_bkmask() {
                        let bit = 1u64 << (cand & 63);
                        if (lvl.w7_t11[cand >> 6] & bit) == 0 {
                            return false;
                        }
                        pt.kronecker_bkmask_w7_bases(lvl.bk_l_base, lvl.bk_h_base, cand)
                    } else {
                        let s = pt.bucket_entries_u8_w::<7>(t11, cand);
                        let mut m0 = 0u64;
                        let mut m1 = 0u64;
                        for &r11 in s {
                            let bit = 1u64 << (r11 & 63);
                            let hi = 0u64.wrapping_sub(u64::from(r11 >> 6));
                            m0 |= bit & !hi;
                            m1 |= bit & hi;
                        }
                        if (m0 | m1) == 0 {
                            return false;
                        }
                        (m0, m1)
                    };
                    if ((m0 & lvl.valid11_pair[0]) | (m1 & lvl.valid11_pair[1])) != 0 {
                        true
                    } else {
                        let a0 = m0 & !lvl.dead11_pair[0];
                        let a1 = m1 & !lvl.dead11_pair[1];
                        if (a0 | a1) == 0 || lvl.unmerged_i12 == 0 {
                            false
                        } else {
                            look_ahead_pair_built1_w::<7, PREBUILT>(
                                tables,
                                scratch,
                                memusage,
                                cand_row,
                                [a0, a1, 0, 0],
                                has_more_siblings,
                            )
                        }
                    }
                } else {
                    let m = if PREBUILT || pt.has_w8_bkmask() {
                        pt.kronecker_bkmask_w8(
                            usize::from(lvl.row_a1),
                            usize::from(lvl.row_a2),
                            cand,
                        )
                    } else {
                        let s = pt.bucket_entries_u8_w::<8>(t11, cand);
                        let mut m = [0u64; 4];
                        for &r11 in s {
                            let r = usize::from(r11);
                            m[(r >> 6) & 3] |= 1u64 << (r & 63);
                        }
                        m
                    };
                    if (m[0] | m[1] | m[2] | m[3]) == 0 {
                        false
                    } else {
                        let v = lvl.valid11_pair;
                        let d = lvl.dead11_pair;
                        if ((m[0] & v[0]) | (m[1] & v[1]) | (m[2] & v[2]) | (m[3] & v[3])) != 0 {
                            true
                        } else {
                            let a0 = m[0] & !d[0];
                            let a1 = m[1] & !d[1];
                            let a2 = m[2] & !d[2];
                            let a3 = m[3] & !d[3];
                            if (a0 | a1 | a2 | a3) == 0 || lvl.unmerged_i12 == 0 {
                                false
                            } else {
                                look_ahead_pair_built1_w::<8, PREBUILT>(
                                    tables,
                                    scratch,
                                    memusage,
                                    cand_row,
                                    [a0, a1, a2, a3],
                                    has_more_siblings,
                                )
                            }
                        }
                    }
                }
            }
        } else {
            look_ahead_fast_pair_w::<W, 3, false, PREBUILT>(
                tables,
                phases,
                -1,
                scratch,
                memusage,
                path_rows,
                cand_row,
                row_phase,
                has_more_siblings,
            ) != 0
        }
    } else {
        look_ahead_fast_pair_w::<W, 3, false, PREBUILT>(
            tables,
            phases,
            -1,
            scratch,
            memusage,
            path_rows,
            cand_row,
            row_phase,
            has_more_siblings,
        ) != 0
    };
    #[cfg(feature = "la-verify")]
    {
        let expected = look_ahead_reference_oracle(
            tables, phases, 3, scratch, memusage, path_rows, cand_row, row_phase,
        );
        assert_eq!(
            res, expected,
            "la-verify mismatch (pair W={W}): cand_row={cand_row} row_phase={row_phase} cand={} fast={res} ref={expected}",
            path_rows[cand_row],
        );
    }
    res
}

/// Slim post-`built1` depth-3 unbudgeted pair lookahead (`1 <= W <= 8`), receiving pre-decoded,
/// `dead11`-stripped `mask11` directly from `look_ahead_pair_w`. Eliminates double `list11` decode,
/// `built0`/`built1` prologue pressure, `init_i12` branch mispredicts, and `if step == 0` remapping.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn look_ahead_pair_built1_w<const W: usize, const PREBUILT: bool>(
    tables: &Tables,
    scratch: &mut WorkerScratch,
    memusage: &AtomicI64,
    cand_row: usize,
    mask11: [u64; 4],
    has_more_siblings: bool,
) -> bool {
    debug_assert!(W != 0 && W <= U8_MAX_WIDTH);
    if W == 0 || W > U8_MAX_WIDTH {
        return false;
    }
    let pt: &PairTables = tables.pair.as_ref().expect("pair tables");
    // SAFETY: Caller already proved `cand_row < scratch.la_levels.len()` and `lvl.built1 == true`.
    let lvl = unsafe { scratch.la_levels.get_unchecked_mut(cand_row) };
    let build_scratch = &mut scratch.build_scratch;

    let row_b2 = usize::from(lvl.row_b2);
    let row_c1 = usize::from(lvl.row_c1);
    let row_c2 = usize::from(lvl.row_c2);
    let row13_known = lvl.row13_known;
    let (l12_ptr, l12_len) = if W == 6 || W == 7 || lvl.list12_use_filt {
        (lvl.list12_filt_u8.as_ptr(), lvl.list12_filt_u8.len())
    } else {
        lvl.list12_pair
    };
    let (l13_ptr, l13_len) = lvl.list13_pair;
    debug_assert!(l12_len > 0 && l13_len > 0);

    let mask_u64s = pair_mask_u64s(W);
    let u33_base = lvl.u33_bits.as_mut_ptr();
    let done_all = lvl.done_i13.as_mut_slice();
    let t22_masks_pair = lvl.t22_masks_pair.as_mut_slice();
    let t22_ready = &mut lvl.t22_ready;
    let t23_masks_pair = lvl.t23_masks_pair.as_slice();
    let use_t23_masks = W == 6 || W == 7 || lvl.list12_use_filt;
    let last_hit_slot = &mut lvl.last_hit_i12;
    let unmerged_slot = &mut lvl.unmerged_i12;
    let valid11 = &mut lvl.valid11_pair;
    let dead11 = &mut lvl.dead11_pair;
    let use_flat_bk = W <= EXT33_MAX_WIDTH && (PREBUILT || pt.is_prebuilt());
    let fast_bk_w7 = W == 7 && (PREBUILT || pt.has_w7_bkmask());
    let fast_bk_w8 = W == U8_MAX_WIDTH && (PREBUILT || pt.has_w8_bkmask());

    let mut i12 = usize::from(*last_hit_slot).min(l12_len - 1);
    let mut rem_i12 = l12_len;
    while rem_i12 != 0 {
        // SAFETY: `i12 < l12_len <= lvl.tables22_pair.len()`, pre-initialized in `built1`.
        let table22_slot = unsafe { lvl.tables22_pair.get_unchecked_mut(i12) };
        let mut table22 = *table22_slot;
        if table22 != DEAD_TABLE_PTR {
            // SAFETY: `i12 < l12_len` and `l12_ptr` points into immutable arena or `list12_filt_u8`.
            let row12 = usize::from(unsafe { *l12_ptr.add(i12) });
            let t22_mask = if W == 6 || W == 7 {
                debug_assert!(i12 * mask_u64s + mask_u64s <= t22_masks_pair.len());
                load_mask_words(t22_masks_pair, i12 * mask_u64s, mask_u64s)
            } else if W != 0 && W <= U8_MAX_WIDTH {
                debug_assert!(i12 < 256);
                let rword = i12 >> 6;
                let rbit = 1u64 << (i12 & 63);
                if (t22_ready[rword] & rbit) == 0 {
                    let m = pt.table_mask_only_p::<W, PREBUILT>(
                        row_b2,
                        row12,
                        &tables.rule_eval,
                        &tables.row_order,
                        build_scratch,
                        memusage,
                    );
                    // SAFETY: `i12 * mask_u64s + mask_u64s <= t22_masks_pair.len()`.
                    store_mask_words(t22_masks_pair, i12 * mask_u64s, m, mask_u64s);
                    t22_ready[rword] |= rbit;
                    m
                } else {
                    // SAFETY: `i12 * mask_u64s + mask_u64s <= t22_masks_pair.len()`.
                    load_mask_words(t22_masks_pair, i12 * mask_u64s, mask_u64s)
                }
            } else {
                pt.table_mask_only_p::<W, PREBUILT>(
                    row_b2,
                    row12,
                    &tables.rule_eval,
                    &tables.row_order,
                    build_scratch,
                    memusage,
                )
            };
            let mut hit11 = [0u64; 4];
            let mut any11 = 0u64;
            for k in 0..mask_u64s {
                let h = mask11[k] & t22_mask[k];
                hit11[k] = h;
                any11 |= h;
            }
            if any11 != 0 {
                if !use_flat_bk && !fast_bk_w7 && !fast_bk_w8 && table22.is_null() {
                    table22 = pt.table_for_p::<W, PREBUILT>(
                        row_b2,
                        row12,
                        &tables.rule_eval,
                        &tables.row_order,
                        build_scratch,
                        memusage,
                    );
                    *table22_slot = table22;
                }
                // SAFETY: `i12 * mask_u64s + mask_u64s <= lvl.u33_bits.len()` and `i12 < done_all.len()`.
                let u33_ptr = unsafe { u33_base.add(i12 * mask_u64s) };
                // SAFETY: `i12 < l12_len <= done_all.len()`.
                let mut done = usize::from(unsafe { *done_all.get_unchecked(i12) });

                if done == l13_len {
                    if W <= EXT33_MAX_WIDTH && has_more_siblings {
                        // SAFETY: `u33_ptr` is valid for `mask_u64s` words (`1` for `W <= 5`).
                        let u0 = unsafe { *u33_ptr };
                        let mut rem = t22_mask[0] & !valid11[0] & !dead11[0];
                        let mut add = 0u64;
                        while rem != 0 {
                            let r11 = rem.trailing_zeros() as usize;
                            rem &= rem - 1;
                            let bk = if use_flat_bk {
                                pt.bucket_mask_flat_w::<W>(row_b2, row12, r11)
                            } else {
                                // SAFETY: `table22` is a valid pair table and `r11 < (1 << W)`.
                                unsafe { pt.bucket_mask_u64_w::<W>(table22, r11) }
                            };
                            if (bk & u0) != 0 {
                                add |= 1u64 << r11;
                            }
                        }
                        valid11[0] |= add;
                        *table22_slot = DEAD_TABLE_PTR;
                        *unmerged_slot -= 1;
                        if (add & hit11[0]) != 0 {
                            *last_hit_slot = i12 as u16;
                            return true;
                        }
                    } else if W <= EXT33_MAX_WIDTH {
                        // SAFETY: `u33_ptr` is valid for 1 word.
                        let u0 = unsafe { *u33_ptr };
                        let mut h = hit11[0];
                        while h != 0 {
                            let r11 = h.trailing_zeros() as usize;
                            h &= h - 1;
                            let bk = if use_flat_bk {
                                pt.bucket_mask_flat_w::<W>(row_b2, row12, r11)
                            } else {
                                // SAFETY: `table22` is a valid pair table and `r11 < (1 << W)`.
                                unsafe { pt.bucket_mask_u64_w::<W>(table22, r11) }
                            };
                            if (bk & u0) != 0 {
                                valid11[0] |= 1u64 << r11;
                                *last_hit_slot = i12 as u16;
                                return true;
                            }
                        }
                    } else if W == 6 {
                        // SAFETY: `u33_ptr` is valid for 1 word; bit `r11` is set in `t22_mask[0]`.
                        let u0 = unsafe { *u33_ptr };
                        let tm0 = t22_mask[0];
                        let mut h = hit11[0];
                        while h != 0 {
                            let r11 = h.trailing_zeros() as usize;
                            h &= h - 1;
                            // SAFETY: `table22` is a valid `W = 6` table and bit `r11`
                            // is set in `tm0`.
                            let bk = unsafe { pt.bucket_mask_nonempty_w6(table22, r11, tm0) };
                            if (bk & u0) != 0 {
                                valid11[0] |= 1u64 << r11;
                                *last_hit_slot = i12 as u16;
                                return true;
                            }
                        }
                    } else if W == 7 {
                        // SAFETY: `u33_ptr` is valid for 2 words.
                        let (u0, u1) = unsafe { (*u33_ptr, *u33_ptr.add(1)) };
                        let p_l3 = ((row_b2 & 15) << 7) | ((row12 & 15) << 3);
                        let p_h4 = ((row_b2 >> 2) << 9) | ((row12 >> 2) << 4);
                        for k in 0..2usize {
                            let mut h = hit11[k];
                            let tm = t22_mask[k];
                            while h != 0 {
                                let bit = h.trailing_zeros() as usize;
                                h &= h - 1;
                                let r11 = (k << 6) | bit;
                                let (bk0, bk1) = w7_bucket_mask_bases(
                                    pt, p_l3, p_h4, r11, table22, k, tm, fast_bk_w7,
                                );
                                if ((bk0 & u0) | (bk1 & u1)) != 0 {
                                    valid11[k] |= 1u64 << bit;
                                    *last_hit_slot = i12 as u16;
                                    return true;
                                }
                            }
                        }
                    } else {
                        // SAFETY: `u33_ptr` is valid for 4 words (`W == 8`).
                        let u = unsafe {
                            [*u33_ptr, *u33_ptr.add(1), *u33_ptr.add(2), *u33_ptr.add(3)]
                        };
                        for k in 0..4usize {
                            let mut h = hit11[k];
                            let tm = t22_mask[k];
                            while h != 0 {
                                let bit = h.trailing_zeros() as usize;
                                h &= h - 1;
                                let r11 = (k << 6) | bit;
                                let hit = if fast_bk_w8 {
                                    let bk = pt.kronecker_bkmask_w8(row_b2, row12, r11);
                                    ((bk[0] & u[0])
                                        | (bk[1] & u[1])
                                        | (bk[2] & u[2])
                                        | (bk[3] & u[3]))
                                        != 0
                                } else {
                                    // SAFETY: `table22` is a valid `W = 8` table and bit `bit`
                                    // is set in `tm`.
                                    let l22 = unsafe {
                                        pt.bucket_entries_u8_nonempty_w8(table22, r11, k, tm)
                                    };
                                    let mut hit = false;
                                    for &r22 in l22 {
                                        let r = usize::from(r22);
                                        if ((u[r >> 6] >> (r & 63)) & 1) != 0 {
                                            hit = true;
                                            break;
                                        }
                                    }
                                    hit
                                };
                                if hit {
                                    valid11[k] |= 1u64 << bit;
                                    *last_hit_slot = i12 as u16;
                                    return true;
                                }
                            }
                        }
                    }
                } else {
                    let mut mask22 = [0u64; 4];
                    if W <= EXT33_MAX_WIDTH {
                        let mut m0 = 0u64;
                        let mut h = hit11[0];
                        while h != 0 {
                            let r11 = h.trailing_zeros() as usize;
                            h &= h - 1;
                            m0 |= if use_flat_bk {
                                pt.bucket_mask_flat_w::<W>(row_b2, row12, r11)
                            } else {
                                // SAFETY: `table22` is a valid pair table and `r11 < (1 << W)`.
                                unsafe { pt.bucket_mask_u64_w::<W>(table22, r11) }
                            };
                        }
                        mask22[0] = m0;
                    } else if W == 6 {
                        let mut m0 = 0u64;
                        let tm0 = t22_mask[0];
                        let mut h = hit11[0];
                        while h != 0 {
                            let r11 = h.trailing_zeros() as usize;
                            h &= h - 1;
                            // SAFETY: `table22` is a valid `W = 6` table and bit `r11`
                            // is set in `tm0`.
                            m0 |= unsafe { pt.bucket_mask_nonempty_w6(table22, r11, tm0) };
                        }
                        mask22[0] = m0;
                    } else if W == 7 {
                        let mut m0 = 0u64;
                        let mut m1 = 0u64;
                        let p_l3 = ((row_b2 & 15) << 7) | ((row12 & 15) << 3);
                        let p_h4 = ((row_b2 >> 2) << 9) | ((row12 >> 2) << 4);
                        for k in 0..2usize {
                            let mut h = hit11[k];
                            let tm = t22_mask[k];
                            while h != 0 {
                                let r11 = (k << 6) | (h.trailing_zeros() as usize);
                                h &= h - 1;
                                let (bk0, bk1) = w7_bucket_mask_bases(
                                    pt, p_l3, p_h4, r11, table22, k, tm, fast_bk_w7,
                                );
                                m0 |= bk0;
                                m1 |= bk1;
                            }
                        }
                        mask22[0] = m0;
                        mask22[1] = m1;
                    } else {
                        for k in 0..4usize {
                            let mut h = hit11[k];
                            let tm = t22_mask[k];
                            while h != 0 {
                                let r11 = (k << 6) | (h.trailing_zeros() as usize);
                                h &= h - 1;
                                if fast_bk_w8 {
                                    let bk = pt.kronecker_bkmask_w8(row_b2, row12, r11);
                                    for j in 0..4 {
                                        mask22[j] |= bk[j];
                                    }
                                } else {
                                    // SAFETY: `table22` is a valid `W = 8` table and bit
                                    // `r11 & 63` is set in `tm`.
                                    let l22 = unsafe {
                                        pt.bucket_entries_u8_nonempty_w8(table22, r11, k, tm)
                                    };
                                    for &r22 in l22 {
                                        let r = usize::from(r22);
                                        mask22[(r >> 6) & 3] |= 1u64 << (r & 63);
                                    }
                                }
                            }
                        }
                    }

                    let mut u_loc = [0u64; 4];
                    if done == usize::from(u16::MAX) {
                        done = 0;
                    } else {
                        let mut hit = 0u64;
                        for k in 0..mask_u64s {
                            // SAFETY: `k < mask_u64s` is within the `i12` `u33_bits` slice.
                            let w_u = unsafe { *u33_ptr.add(k) };
                            u_loc[k] = w_u;
                            hit |= mask22[k] & w_u;
                        }
                        if hit != 0 {
                            if W <= 6 && (hit11[0] & hit11[0].wrapping_sub(1)) == 0 {
                                valid11[0] |= hit11[0];
                            } else if W == 7
                                && ((hit11[0] == 0 && (hit11[1] & hit11[1].wrapping_sub(1)) == 0)
                                    || (hit11[1] == 0
                                        && (hit11[0] & hit11[0].wrapping_sub(1)) == 0))
                            {
                                valid11[0] |= hit11[0];
                                valid11[1] |= hit11[1];
                            }
                            *last_hit_slot = i12 as u16;
                            return true;
                        }
                    }

                    while done < l13_len {
                        let i13 = done;
                        done += 1;
                        let m23_word = if use_t23_masks {
                            // SAFETY: `i13 * mask_u64s + (row12 >> 6) < l13_len * mask_u64s`.
                            let m = unsafe {
                                *t23_masks_pair.get_unchecked(i13 * mask_u64s + (row12 >> 6))
                            };
                            if ((m >> (row12 & 63)) & 1) == 0 {
                                continue;
                            }
                            m
                        } else {
                            0u64
                        };
                        let row13 = if row13_known {
                            row_c1
                        } else {
                            // SAFETY: `i13 < l13_len` and `l13_ptr` points into immutable arena (`W <= 8`).
                            unsafe { usize::from(*l13_ptr.add(i13)) }
                        };
                        if W <= EXT33_MAX_WIDTH {
                            let w33 = pt.ext33_for_p::<W, PREBUILT>(
                                row_c2,
                                row13,
                                row12,
                                &tables.rule_eval,
                                &tables.row_order,
                                build_scratch,
                                memusage,
                            );
                            u_loc[0] |= w33;
                            if (mask22[0] & w33) != 0 {
                                // SAFETY: `u33_ptr` has 1 word and `i12 < done_all.len()`.
                                unsafe {
                                    *u33_ptr = u_loc[0];
                                    *done_all.get_unchecked_mut(i12) = done as u16;
                                }
                                if (hit11[0] & hit11[0].wrapping_sub(1)) == 0 {
                                    valid11[0] |= hit11[0];
                                }
                                *last_hit_slot = i12 as u16;
                                return true;
                            }
                        } else {
                            debug_assert!(use_t23_masks);
                            let table23 = pt.table_for_p::<W, PREBUILT>(
                                row_c2,
                                row13,
                                &tables.rule_eval,
                                &tables.row_order,
                                build_scratch,
                                memusage,
                            );
                            // SAFETY: `table23` is valid and bit `row12` is set in `m23`.
                            let list23 = unsafe {
                                if W == 6 {
                                    pt.bucket_entries_u8_nonempty_w6(table23, row12, m23_word)
                                } else if W == 7 {
                                    pt.bucket_entries_u8_nonempty_w7(
                                        table23,
                                        row12,
                                        row12 >> 6,
                                        m23_word,
                                    )
                                } else {
                                    pt.bucket_entries_u8_nonempty_w8(
                                        table23,
                                        row12,
                                        row12 >> 6,
                                        m23_word,
                                    )
                                }
                            };
                            let mut ext = [0u64; 4];
                            for &r23 in list23 {
                                let w33 = pt.table_mask_only_p::<W, PREBUILT>(
                                    row13,
                                    usize::from(r23),
                                    &tables.rule_eval,
                                    &tables.row_order,
                                    build_scratch,
                                    memusage,
                                );
                                for k in 0..mask_u64s {
                                    ext[k] |= w33[k];
                                }
                            }
                            let mut new_hit = 0u64;
                            for k in 0..mask_u64s {
                                u_loc[k] |= ext[k];
                                new_hit |= mask22[k] & ext[k];
                            }
                            if new_hit != 0 {
                                // Watermark invariant: all `r23` in `list23` are merged into `u_loc`.
                                // SAFETY: `u33_ptr` has `mask_u64s` words and `i12 < done_all.len()`.
                                unsafe {
                                    for (k, &v) in u_loc.iter().enumerate().take(mask_u64s) {
                                        *u33_ptr.add(k) = v;
                                    }
                                    *done_all.get_unchecked_mut(i12) = done as u16;
                                }
                                if W == 6 && (hit11[0] & hit11[0].wrapping_sub(1)) == 0 {
                                    valid11[0] |= hit11[0];
                                } else if W == 7
                                    && ((hit11[0] == 0
                                        && (hit11[1] & hit11[1].wrapping_sub(1)) == 0)
                                        || (hit11[1] == 0
                                            && (hit11[0] & hit11[0].wrapping_sub(1)) == 0))
                                {
                                    valid11[0] |= hit11[0];
                                    valid11[1] |= hit11[1];
                                }
                                *last_hit_slot = i12 as u16;
                                return true;
                            }
                        }
                    }

                    // SAFETY: `u33_ptr` has `mask_u64s` words and `i12 < done_all.len()`.
                    unsafe {
                        for (k, &v) in u_loc.iter().enumerate().take(mask_u64s) {
                            *u33_ptr.add(k) = v;
                        }
                        *done_all.get_unchecked_mut(i12) = done as u16;
                    }
                    let mut any_u33 = 0u64;
                    for &v in u_loc.iter().take(mask_u64s) {
                        any_u33 |= v;
                    }
                    if any_u33 == 0 {
                        *table22_slot = DEAD_TABLE_PTR;
                        *unmerged_slot -= 1;
                    } else if W <= EXT33_MAX_WIDTH && has_more_siblings {
                        let u0 = u_loc[0];
                        let mut rem = t22_mask[0] & !valid11[0] & !dead11[0] & !mask11[0];
                        let mut add = 0u64;
                        while rem != 0 {
                            let r11 = rem.trailing_zeros() as usize;
                            rem &= rem - 1;
                            let bk = if use_flat_bk {
                                pt.bucket_mask_flat_w::<W>(row_b2, row12, r11)
                            } else {
                                // SAFETY: `table22` is a valid pair table and `r11 < (1 << W)`.
                                unsafe { pt.bucket_mask_u64_w::<W>(table22, r11) }
                            };
                            if (bk & u0) != 0 {
                                add |= 1u64 << r11;
                            }
                        }
                        valid11[0] |= add;
                        *table22_slot = DEAD_TABLE_PTR;
                        *unmerged_slot -= 1;
                    }
                }
            }
        }
        rem_i12 -= 1;
        i12 += 1;
        if i12 == l12_len {
            i12 = 0;
        }
    }
    for k in 0..mask_u64s {
        dead11[k] |= mask11[k];
    }
    false
}

/// `const W`-specialized depth-3 unbudgeted factored-cone lookahead entrypoint (O4).
#[inline(always)]
pub fn look_ahead_factored_w<const W: usize>(
    tables: &Tables,
    phases: &Phases,
    scratch: &mut WorkerScratch,
    memusage: &AtomicI64,
    path_rows: &[Row],
    cand_row: usize,
    row_phase: usize,
) -> bool {
    let res = if phases.is_c3_phase(row_phase) {
        look_ahead_c3_factored_w::<W, 3, false>(
            tables, phases, -1, scratch, path_rows, cand_row, row_phase,
        ) != 0
    } else if (6..=12).contains(&W) && cand_row < scratch.la_levels.len() && {
        // SAFETY: `cand_row < scratch.la_levels.len()` and `cand_row < path_rows.len()`.
        unsafe {
            let lvl = scratch.la_levels.get_unchecked(cand_row);
            lvl.built0 && {
                let fac = tables.factored_ref();
                let lr = fac_low_result_bits(W);
                let hr = fac_high_result_bits(W);
                let table11 = lvl.table11_fac;
                let cand = usize::from(*path_rows.get_unchecked(cand_row));
                let p11l = (table11 & 0xFFFF) as usize;
                let p11h = (table11 >> 16) as usize;
                let ov11_mask = *fac
                    .low_half_masks
                    .as_ptr()
                    .add((p11l << lr) | (cand & ((1usize << lr) - 1)))
                    & *fac
                        .high_half_masks
                        .as_ptr()
                        .add((p11h << hr) | (cand >> lr));
                ov11_mask == 0 || (lvl.built1 && (lvl.list12.is_empty() || lvl.list13.is_empty()))
            }
        }
    } {
        false
    } else {
        look_ahead_fast_factored_w::<W, 3, false>(
            tables, phases, -1, scratch, path_rows, cand_row, row_phase,
        ) != 0
    };
    #[cfg(feature = "la-verify")]
    {
        let expected = look_ahead_reference_oracle(
            tables, phases, 3, scratch, memusage, path_rows, cand_row, row_phase,
        );
        assert_eq!(
            res, expected,
            "la-verify mismatch (factored W={W}): cand_row={cand_row} row_phase={row_phase} cand={} fast={res} ref={expected}",
            path_rows[cand_row],
        );
    }
    #[cfg(not(feature = "la-verify"))]
    let _ = memusage;
    res
}

/// Fast inline common-mask rejection for already-built split levels: avoids the out-of-line
/// `look_ahead_split_inner_w` call frame on the ~78% of candidate tests whose overlap mask is
/// empty. Returns `false` when the level is not built yet (the inner path handles the build).
#[inline(always)]
fn split_common_is_zero<const W: usize>(
    scratch: &WorkerScratch,
    path_rows: &[Row],
    cand_row: usize,
) -> bool {
    if W == 0 || cand_row >= scratch.split_levels.len() {
        return false;
    }
    // SAFETY: `cand_row < scratch.split_levels.len()` checked above.
    let sl = unsafe { scratch.split_levels.get_unchecked(cand_row) };
    if !sl.built {
        return false;
    }
    debug_assert!(cand_row < path_rows.len());
    // SAFETY: `cand_row` is a valid row index supplied by the search path.
    let cand = usize::from(unsafe { *path_rows.get_unchecked(cand_row) });
    let lr = fac_low_result_bits(W);
    let rm = (1usize << lr) - 1;
    let cand_low = cand & rm;
    let cand_high = cand >> lr;
    // SAFETY: `split_build_w` set both mask pointers into immutable `FactoredTables` buffers
    // and `cand_low`/`cand_high` stay below `2^result_bits`.
    let common = unsafe { *sl.low_mask_ptr.add(cand_low) & *sl.high_mask_ptr.add(cand_high) };
    common == 0
}

/// `const W`-specialized depth-3 split-cone lookahead entrypoint (O4).
#[inline(always)]
#[expect(
    clippy::too_many_arguments,
    reason = "matches look_ahead hot-path signature without extra indirection"
)]
pub fn look_ahead_split_w<const W: usize>(
    tables: &Tables,
    phases: &Phases,
    split_cache: &SplitCache,
    scratch: &mut WorkerScratch,
    memusage: &AtomicI64,
    path_rows: &[Row],
    cand_row: usize,
    row_phase: usize,
    has_more_siblings: bool,
) -> bool {
    if split_common_is_zero::<W>(scratch, path_rows, cand_row) {
        #[cfg(feature = "la-verify")]
        {
            let expected = look_ahead_reference_oracle(
                tables, phases, 3, scratch, memusage, path_rows, cand_row, row_phase,
            );
            assert!(
                !expected,
                "la-verify mismatch (split precheck W={W}): cand_row={cand_row} row_phase={row_phase} cand={}",
                path_rows[cand_row],
            );
        }
        return false;
    }
    let res = look_ahead_split_inner_w::<W>(
        tables,
        phases,
        split_cache,
        scratch,
        path_rows,
        cand_row,
        row_phase,
        has_more_siblings,
    );
    #[cfg(feature = "la-verify")]
    {
        let expected = look_ahead_reference_oracle(
            tables, phases, 3, scratch, memusage, path_rows, cand_row, row_phase,
        );
        assert_eq!(
            res, expected,
            "la-verify mismatch (split W={W}): cand_row={cand_row} row_phase={row_phase} cand={} fast={res} ref={expected}",
            path_rows[cand_row],
        );
    }
    #[cfg(not(feature = "la-verify"))]
    let _ = memusage;
    res
}

/// Unified pair-table cone lookahead (`W != 0` compile-time width, `W == 0` dynamic width;
/// `DEPTH in {1, 2, 3}`; `BUDGETED` for hybrid mode). Eliminates per-level `memset` via
/// `init_i12`/`init_i13` high-water marks and maintains level-wide `valid11_pair`/`dead11_pair`.
#[allow(clippy::too_many_arguments)]
fn look_ahead_fast_pair_w<
    const W: usize,
    const DEPTH: u8,
    const BUDGETED: bool,
    const PREBUILT: bool,
>(
    tables: &Tables,
    phases: &Phases,
    budget: i64,
    scratch: &mut WorkerScratch,
    memusage: &AtomicI64,
    path_rows: &[Row],
    cand_row: usize,
    row_phase: usize,
    has_more_siblings: bool,
) -> i32 {
    let w = eff_w::<W>(tables.width);
    let pt: &PairTables = tables.pair.as_ref().expect("pair tables");
    scratch.ensure_la_level(cand_row);
    // SAFETY: `ensure_la_level(cand_row)` guarantees `cand_row < scratch.la_levels.len()`.
    let lvl = unsafe { scratch.la_levels.get_unchecked_mut(cand_row) };
    let build_scratch = &mut scratch.build_scratch;

    if !lvl.built0 {
        let p = phases.period;
        let f = phases.fwd_off[row_phase];
        let d = phases.double_off[row_phase];
        let t = phases.triple_off[row_phase];
        let row13_known = t >= p;
        let row_a1 = usize::from(path_rows[cand_row - p - f]);
        let row_a2 = usize::from(path_rows[cand_row - f]);
        let row_b1 = usize::from(path_rows[cand_row - p - d]);
        let row_b2 = usize::from(path_rows[cand_row - d]);
        let row_c2 = usize::from(path_rows[cand_row - t]);
        let row_c1 = if row13_known {
            usize::from(path_rows[cand_row + p - t])
        } else {
            usize::from(path_rows[cand_row - p - t])
        };
        lvl.table11_pair = if (w <= EXT33_MAX_WIDTH && (PREBUILT || pt.is_prebuilt()))
            || (w == 7 && (PREBUILT || pt.has_w7_bkmask()))
            || (w == U8_MAX_WIDTH && (PREBUILT || pt.has_w8_bkmask()))
        {
            ptr::null()
        } else {
            pt.table_for_p::<W, PREBUILT>(
                row_a1,
                row_a2,
                &tables.rule_eval,
                &tables.row_order,
                build_scratch,
                memusage,
            )
        };
        lvl.row13_known = row13_known;
        lvl.row_a1 = row_a1 as u16;
        lvl.row_a2 = row_a2 as u16;
        lvl.row_b1 = row_b1 as u16;
        lvl.row_b2 = row_b2 as u16;
        lvl.row_c1 = row_c1 as u16;
        lvl.row_c2 = row_c2 as u16;
        if w == 7 {
            let p_l = ((row_a1 & 15) << 4) | (row_a2 & 15);
            let p_h = ((row_a1 >> 2) << 5) | (row_a2 >> 2);
            lvl.bk_l_base = p_l << 3;
            lvl.bk_h_base = p_h << 4;
            let m = pt.table_mask_only_p::<7, PREBUILT>(
                row_a1,
                row_a2,
                &tables.rule_eval,
                &tables.row_order,
                build_scratch,
                memusage,
            );
            lvl.w7_t11 = [m[0], m[1]];
        }
        lvl.built0 = true;
    }

    let fast_bk_w7 = w == 7 && (PREBUILT || pt.has_w7_bkmask());
    let fast_bk_w8 = w == U8_MAX_WIDTH && (PREBUILT || pt.has_w8_bkmask());
    let table11 = lvl.table11_pair;
    let cand = usize::from(path_rows[cand_row]);
    let mut mask11 = [0u64; 4];
    // SAFETY: `table11` came from `pt.table_for_w::<W>` (or is null when a Kronecker/flat
    // bucket mask is used below) and `cand < (1 << w)`.
    let (list11_ptr, len11) = unsafe {
        if w <= 6 {
            let row_a1 = usize::from(lvl.row_a1);
            let row_a2 = usize::from(lvl.row_a2);
            let m0 = if w <= EXT33_MAX_WIDTH && (PREBUILT || pt.is_prebuilt()) {
                pt.bucket_mask_flat_w::<W>(row_a1, row_a2, cand)
            } else {
                pt.bucket_mask_u64_w::<W>(table11, cand)
            };
            if m0 == 0 {
                return 0;
            }
            mask11[0] = m0;
            (ptr::null(), m0.count_ones() as usize)
        } else if w == 7 {
            let (m0, m1) = if fast_bk_w7 {
                let bit = 1u64 << (cand & 63);
                if (lvl.w7_t11[cand >> 6] & bit) == 0 {
                    return 0;
                }
                pt.kronecker_bkmask_w7_bases(lvl.bk_l_base, lvl.bk_h_base, cand)
            } else {
                let s = pt.bucket_entries_u8_w::<7>(table11, cand);
                let mut m0 = 0u64;
                let mut m1 = 0u64;
                for &r11 in s {
                    let bit = 1u64 << (r11 & 63);
                    let hi = 0u64.wrapping_sub(u64::from(r11 >> 6));
                    m0 |= bit & !hi;
                    m1 |= bit & hi;
                }
                if (m0 | m1) == 0 {
                    return 0;
                }
                (m0, m1)
            };
            mask11[0] = m0;
            mask11[1] = m1;
            (ptr::null(), (m0.count_ones() + m1.count_ones()) as usize)
        } else if w == U8_MAX_WIDTH && fast_bk_w8 {
            let m = pt.kronecker_bkmask_w8(usize::from(lvl.row_a1), usize::from(lvl.row_a2), cand);
            if (m[0] | m[1] | m[2] | m[3]) == 0 {
                return 0;
            }
            mask11 = m;
            (
                ptr::null(),
                (m[0].count_ones() + m[1].count_ones() + m[2].count_ones() + m[3].count_ones())
                    as usize,
            )
        } else if w <= U8_MAX_WIDTH {
            let s = pt.bucket_entries_u8_w::<W>(table11, cand);
            if s.is_empty() {
                return 0;
            }
            (s.as_ptr(), s.len())
        } else {
            let s = pt.bucket_entries_u16_w::<W>(table11, cand);
            if s.is_empty() {
                return 0;
            }
            (s.as_ptr().cast::<u8>(), s.len())
        }
    };

    if !lvl.built1 {
        let row_b1 = usize::from(lvl.row_b1);
        let row_b2 = usize::from(lvl.row_b2);
        let row_a2 = usize::from(lvl.row_a2);
        let row_c1 = usize::from(lvl.row_c1);
        let row_c2 = usize::from(lvl.row_c2);
        let tb = pt.table_for_p::<W, PREBUILT>(
            row_b1,
            row_b2,
            &tables.rule_eval,
            &tables.row_order,
            build_scratch,
            memusage,
        );
        // SAFETY: `tb` came from `pt.table_for_p::<W, PREBUILT>` and `row_a2 < (1 << w)`.
        let l12_pair = unsafe {
            if w <= U8_MAX_WIDTH {
                let s = pt.bucket_entries_u8_w::<W>(tb, row_a2);
                (s.as_ptr(), s.len())
            } else {
                let s = pt.bucket_entries_u16_w::<W>(tb, row_a2);
                (s.as_ptr().cast::<u8>(), s.len())
            }
        };
        let l13 = if DEPTH == 1 || l12_pair.1 == 0 {
            (ptr::null(), 0usize)
        } else if !lvl.row13_known {
            let tc = pt.table_for_p::<W, PREBUILT>(
                row_c1,
                row_c2,
                &tables.rule_eval,
                &tables.row_order,
                build_scratch,
                memusage,
            );
            // SAFETY: `tc` came from `pt.table_for_p::<W, PREBUILT>` and `row_b2 < (1 << w)`.
            unsafe {
                if w <= U8_MAX_WIDTH {
                    let s = pt.bucket_entries_u8_w::<W>(tc, row_b2);
                    (s.as_ptr(), s.len())
                } else {
                    let s = pt.bucket_entries_u16_w::<W>(tc, row_b2);
                    (s.as_ptr().cast::<u8>(), s.len())
                }
            }
        } else {
            (ptr::null(), 1usize)
        };
        lvl.list12_pair = l12_pair;
        lvl.list13_pair = l13;
        lvl.list12_use_filt = false;
        let mut eff_l12_len = l12_pair.1;
        // Skip eager `t23_masks_pair` + `list12_filt_u8` on `DEPTH == 3 && W <= 5` (prebuilt
        // 1-load `ext33_u32`). Keep it for `DEPTH == 2` and `W = 6..=8` (eliminates 50-80%
        // of dead `r12`s per level and caches `t23_masks_pair[i13]` in L1d for rank `ext33`).
        if (DEPTH == 2 || (DEPTH == 3 && w > EXT33_MAX_WIDTH))
            && w <= U8_MAX_WIDTH
            && l12_pair.1 > 0
            && l13.1 > 0
        {
            let mask_u64s = pair_mask_u64s(w);
            let need = l13.1 * mask_u64s;
            if lvl.t23_masks_pair.len() < need {
                lvl.t23_masks_pair.resize(need, 0);
            }
            let mut any_r12 = [0u64; 4];
            for i13 in 0..l13.1 {
                let row13 = if lvl.row13_known {
                    row_c1
                } else {
                    // SAFETY: `i13 < l13.1` and `l13.0` points into the immutable arena (`w <= 8`).
                    unsafe { usize::from(*l13.0.add(i13)) }
                };
                let m23 = if PREBUILT && (W == 6 || W == 7) {
                    let m2 = pt.prebuilt_pair_mask_w67::<W>(row_c2, row13);
                    [m2[0], m2[1], 0, 0]
                } else {
                    pt.table_mask_only_p::<W, PREBUILT>(
                        row_c2,
                        row13,
                        &tables.rule_eval,
                        &tables.row_order,
                        build_scratch,
                        memusage,
                    )
                };
                // SAFETY: `i13 * mask_u64s + mask_u64s <= need <= lvl.t23_masks_pair.len()`.
                unsafe {
                    let dst = lvl.t23_masks_pair.as_mut_ptr().add(i13 * mask_u64s);
                    if mask_u64s == 1 {
                        *dst = m23[0];
                        any_r12[0] |= m23[0];
                    } else if mask_u64s == 2 {
                        *dst = m23[0];
                        *dst.add(1) = m23[1];
                        any_r12[0] |= m23[0];
                        any_r12[1] |= m23[1];
                    } else {
                        for k in 0..mask_u64s {
                            *dst.add(k) = m23[k];
                            any_r12[k] |= m23[k];
                        }
                    }
                }
            }
            lvl.list12_filt_u8.clear();
            let need_cap = if w <= 6 { 1usize << w } else { l12_pair.1 };
            if lvl.list12_filt_u8.capacity() < need_cap {
                lvl.list12_filt_u8.reserve(need_cap);
            }
            let filt_ptr = lvl.list12_filt_u8.as_mut_ptr();
            let mut out_len = 0usize;
            if w <= 6 {
                let raw12 = if w <= EXT33_MAX_WIDTH && (PREBUILT || pt.is_prebuilt()) {
                    pt.bucket_mask_flat_w::<W>(row_b1, row_b2, row_a2)
                } else {
                    // SAFETY: `tb` is valid and `row_a2 < (1 << w)`.
                    unsafe { pt.bucket_mask_u64_w::<W>(tb, row_a2) }
                };
                let mut m12 = raw12 & any_r12[0];
                while m12 != 0 {
                    // SAFETY: `out_len < 1 << w <= capacity`.
                    unsafe { *filt_ptr.add(out_len) = m12.trailing_zeros() as u8 };
                    out_len += 1;
                    m12 &= m12 - 1;
                }
            } else {
                // SAFETY: `l12_pair` points into the immutable arena (`w in 7..=8`).
                let raw_l12 = unsafe { std::slice::from_raw_parts(l12_pair.0, l12_pair.1) };
                for &r12 in raw_l12 {
                    let r = usize::from(r12);
                    if ((any_r12[r >> 6] >> (r & 63)) & 1) != 0 {
                        // SAFETY: `out_len <= raw_l12.len() == l12_pair.1 <= need_cap`.
                        unsafe { *filt_ptr.add(out_len) = r12 };
                        out_len += 1;
                    }
                }
            }
            // SAFETY: `out_len <= need_cap <= capacity` and all written slots are initialized.
            unsafe { lvl.list12_filt_u8.set_len(out_len) };
            lvl.list12_use_filt = true;
            eff_l12_len = out_len;
        }
        if lvl.tables22_pair.len() < eff_l12_len {
            lvl.tables22_pair.resize(eff_l12_len, ptr::null());
        }
        if w <= U8_MAX_WIDTH {
            let mask_u64s = pair_mask_u64s(w);
            let need = eff_l12_len * mask_u64s;
            if lvl.t22_masks_pair.len() < need {
                lvl.t22_masks_pair.resize(need, 0);
            }
            lvl.t22_ready = [0u64; 4];
        }
        if DEPTH >= 2 && w > U8_MAX_WIDTH && lvl.tables23_pair.len() < l13.1 {
            lvl.tables23_pair.resize(l13.1, ptr::null());
        }
        if DEPTH >= 2 && lvl.done_i13.len() < eff_l12_len {
            lvl.done_i13.resize(eff_l12_len, u16::MAX);
        }
        if DEPTH == 3 && w <= 9 {
            let mask_u64s = pair_mask_u64s(w);
            let need = eff_l12_len * mask_u64s;
            if lvl.u33_bits.len() < need {
                lvl.u33_bits.resize(need, 0);
            }
        }
        if w <= U8_MAX_WIDTH {
            // For `DEPTH == 3` at `W = 6/7`, fuse the per-level resets and precompute all
            // `table_mask(row_b2, row12)` entries once so the per-candidate `built1` loop needs
            // no ready-bit checks or lazy fills. Lists are at most 64/128 entries at these widths.
            if DEPTH == 3 && (w == 6 || w == 7) && lvl.list12_use_filt {
                let mask_u64s = pair_mask_u64s(w);
                let src_ptr = lvl.list12_filt_u8.as_ptr();
                let t22_ptr = lvl.t22_masks_pair.as_mut_ptr();
                let tables22_ptr = lvl.tables22_pair.as_mut_ptr();
                let done_ptr = lvl.done_i13.as_mut_ptr();
                for i12 in 0..eff_l12_len {
                    // SAFETY: `i12 < eff_l12_len == lvl.list12_filt_u8.len()` and the pointer
                    // arrays were resized above.
                    let row12 = usize::from(unsafe { *src_ptr.add(i12) });
                    let m = if PREBUILT && (W == 6 || W == 7) {
                        let m2 = pt.prebuilt_pair_mask_w67::<W>(row_b2, row12);
                        [m2[0], m2[1], 0, 0]
                    } else {
                        pt.table_mask_only_p::<W, PREBUILT>(
                            row_b2,
                            row12,
                            &tables.rule_eval,
                            &tables.row_order,
                            build_scratch,
                            memusage,
                        )
                    };
                    // SAFETY: all destination arrays have at least `eff_l12_len` entries.
                    unsafe {
                        *tables22_ptr.add(i12) = ptr::null();
                        *done_ptr.add(i12) = u16::MAX;
                        let dst = t22_ptr.add(i12 * mask_u64s);
                        if mask_u64s == 1 {
                            *dst = m[0];
                        } else if mask_u64s == 2 {
                            *dst = m[0];
                            *dst.add(1) = m[1];
                        } else {
                            for (k, &word) in m.iter().enumerate().take(mask_u64s) {
                                *dst.add(k) = word;
                            }
                        }
                    }
                }
            } else {
                lvl.tables22_pair[..eff_l12_len].fill(ptr::null());
                if DEPTH >= 2 {
                    lvl.done_i13[..eff_l12_len].fill(u16::MAX);
                }
            }
            lvl.init_i12 = eff_l12_len as u16;
        } else {
            lvl.init_i12 = 0;
        }
        lvl.init_i13 = 0;
        lvl.last_hit_i12 = 0;
        lvl.valid11_pair = [0u64; 4];
        if eff_l12_len == 0 || (DEPTH >= 2 && l13.1 == 0) {
            lvl.dead11_pair = [u64::MAX; 4];
            lvl.unmerged_i12 = 0;
        } else {
            lvl.dead11_pair = [0u64; 4];
            lvl.unmerged_i12 = eff_l12_len as u16;
        }
        lvl.built1 = true;
    }
    if W != 0 && W <= U8_MAX_WIDTH && DEPTH == 3 && !BUDGETED {
        if lvl.unmerged_i12 == 0 {
            return 0;
        }
        return i32::from(look_ahead_pair_built1_w::<W, PREBUILT>(
            tables,
            scratch,
            memusage,
            cand_row,
            mask11,
            has_more_siblings,
        ));
    }
    let row_b2 = usize::from(lvl.row_b2);
    let row_c1 = usize::from(lvl.row_c1);
    let row_c2 = usize::from(lvl.row_c2);
    let row13_known = lvl.row13_known;
    let (l12_ptr, l12_len) = if lvl.list12_use_filt {
        (lvl.list12_filt_u8.as_ptr(), lvl.list12_filt_u8.len())
    } else {
        lvl.list12_pair
    };
    let (l13_ptr, l13_len) = lvl.list13_pair;
    if l12_len == 0 || (DEPTH >= 2 && l13_len == 0) {
        return 0;
    }

    // O31a+: Level-wide `valid11_pair` hit + `dead11_pair` strip/reject (`W <= 8`).
    let mask_u64s = pair_mask_u64s(w);
    if w <= U8_MAX_WIDTH {
        if w <= 6 {
            let m0 = mask11[0];
            if (m0 & lvl.valid11_pair[0]) != 0 {
                return 1;
            }
            let active0 = m0 & !lvl.dead11_pair[0];
            if active0 == 0 || lvl.unmerged_i12 == 0 {
                return 0;
            }
            mask11[0] = active0;
        } else if w == 7 {
            let mut m0 = mask11[0];
            let mut m1 = mask11[1];
            if ((m0 & lvl.valid11_pair[0]) | (m1 & lvl.valid11_pair[1])) != 0 {
                return 1;
            }
            m0 &= !lvl.dead11_pair[0];
            m1 &= !lvl.dead11_pair[1];
            if (m0 | m1) == 0 || lvl.unmerged_i12 == 0 {
                return 0;
            }
            mask11[0] = m0;
            mask11[1] = m1;
        } else {
            if !fast_bk_w8 {
                // SAFETY: `list11_ptr..list11_ptr + len11` points into the immutable arena.
                let list11 = unsafe { std::slice::from_raw_parts(list11_ptr, len11) };
                for &r11 in list11 {
                    let r = usize::from(r11);
                    mask11[(r >> 6) & 3] |= 1u64 << (r & 63);
                }
            }
            let v = lvl.valid11_pair;
            if ((mask11[0] & v[0]) | (mask11[1] & v[1]) | (mask11[2] & v[2]) | (mask11[3] & v[3]))
                != 0
            {
                return 1;
            }
            let d = lvl.dead11_pair;
            let mut any_live = 0u64;
            for k in 0..4 {
                mask11[k] &= !d[k];
                any_live |= mask11[k];
            }
            if any_live == 0 || lvl.unmerged_i12 == 0 {
                return 0;
            }
        }
    }

    if DEPTH == 1 || DEPTH == 2 || w <= 9 {
        let u33_all = lvl.u33_bits.as_mut_slice();
        let done_all = lvl.done_i13.as_mut_slice();
        let t22_masks_pair = lvl.t22_masks_pair.as_mut_slice();
        let t22_ready = &mut lvl.t22_ready;
        let tables23 = lvl.tables23_pair.as_mut_slice();
        let t23_masks_pair = lvl.t23_masks_pair.as_slice();
        let use_t23_masks = lvl.list12_use_filt;
        let last_hit_slot = &mut lvl.last_hit_i12;
        let init_i12_slot = &mut lvl.init_i12;
        let init_i13_slot = &mut lvl.init_i13;
        let unmerged_slot = &mut lvl.unmerged_i12;
        let valid11 = &mut lvl.valid11_pair;
        let dead11 = &mut lvl.dead11_pair;
        let use_flat_bk = w <= EXT33_MAX_WIDTH && (PREBUILT || pt.is_prebuilt());

        let mut work = 0i64;
        let start_hint = usize::from(*last_hit_slot).min(l12_len - 1);
        for step in 0..l12_len {
            let i12 = if step == 0 {
                start_hint
            } else if step <= start_hint {
                step - 1
            } else {
                step
            };
            debug_assert!(i12 <= usize::from(*init_i12_slot));
            // SAFETY: `i12 < l12_len <= lvl.tables22_pair.len()`.
            let table22_slot = unsafe { lvl.tables22_pair.get_unchecked_mut(i12) };
            let mut table22 = if w <= U8_MAX_WIDTH {
                *table22_slot
            } else if i12 == usize::from(*init_i12_slot) {
                *init_i12_slot = (i12 + 1) as u16;
                *table22_slot = ptr::null();
                if DEPTH >= 2 {
                    // SAFETY: `i12 < l12_len <= done_all.len()`.
                    unsafe {
                        *done_all.get_unchecked_mut(i12) = u16::MAX;
                    }
                }
                ptr::null()
            } else {
                *table22_slot
            };
            if table22 == DEAD_TABLE_PTR {
                continue;
            }
            // SAFETY: `i12 < l12_len` and `l12_ptr` points into the immutable `PairTables` arena.
            let row12 = unsafe {
                if w <= U8_MAX_WIDTH {
                    usize::from(*l12_ptr.add(i12))
                } else {
                    usize::from(*l12_ptr.cast::<u16>().add(i12))
                }
            };
            let mut t22_mask = [0u64; 4];
            let mut hit11 = [0u64; 4];
            if w <= U8_MAX_WIDTH {
                debug_assert!(i12 < 256);
                let rword = i12 >> 6;
                let rbit = 1u64 << (i12 & 63);
                t22_mask = if (t22_ready[rword] & rbit) == 0 {
                    let m = pt.table_mask_only_p::<W, PREBUILT>(
                        row_b2,
                        row12,
                        &tables.rule_eval,
                        &tables.row_order,
                        build_scratch,
                        memusage,
                    );
                    // SAFETY: `i12 * mask_u64s + mask_u64s <= t22_masks_pair.len()`.
                    store_mask_words(t22_masks_pair, i12 * mask_u64s, m, mask_u64s);
                    t22_ready[rword] |= rbit;
                    m
                } else {
                    // SAFETY: `i12 * mask_u64s + mask_u64s <= t22_masks_pair.len()`.
                    load_mask_words(t22_masks_pair, i12 * mask_u64s, mask_u64s)
                };
                if DEPTH == 1 || DEPTH == 2 {
                    // For `DEPTH == 2`, `list12_filt_u8` already verified `exists row13 in list13`
                    // with `has_row(table23(row_c2, row13), row12)` in `built1`.
                    for k in 0..mask_u64s {
                        valid11[k] |= t22_mask[k];
                    }
                    *table22_slot = DEAD_TABLE_PTR;
                    *unmerged_slot -= 1;
                    let mut any11 = 0u64;
                    for k in 0..mask_u64s {
                        any11 |= mask11[k] & t22_mask[k];
                    }
                    if any11 != 0 {
                        *last_hit_slot = i12 as u16;
                        return 1;
                    }
                    continue;
                }
                let mut any11 = 0u64;
                for k in 0..mask_u64s {
                    let h = mask11[k] & t22_mask[k];
                    hit11[k] = h;
                    any11 |= h;
                }
                if BUDGETED {
                    work += len11 as i64;
                }
                if any11 == 0 {
                    continue;
                }
            } else {
                if table22.is_null() {
                    table22 = pt.table_for_p::<W, PREBUILT>(
                        row_b2,
                        row12,
                        &tables.rule_eval,
                        &tables.row_order,
                        build_scratch,
                        memusage,
                    );
                    *table22_slot = table22;
                }
                if DEPTH == 1 || DEPTH == 2 {
                    // SAFETY: `list11_ptr..list11_ptr + len11` points into the immutable arena.
                    let list11 =
                        unsafe { std::slice::from_raw_parts(list11_ptr.cast::<u16>(), len11) };
                    let mut any_r11 = false;
                    for &r11 in list11 {
                        // SAFETY: `table22` is a valid pair table and `r11 < (1 << w)`.
                        if unsafe { pt.has_row_w::<W>(table22, usize::from(r11)) } {
                            any_r11 = true;
                            break;
                        }
                    }
                    if !any_r11 {
                        continue;
                    }
                    if DEPTH == 1 {
                        *last_hit_slot = i12 as u16;
                        return 1;
                    }
                }
            }

            if DEPTH == 2 {
                // SAFETY: `i12 < l12_len <= done_all.len()`.
                if unsafe { *done_all.get_unchecked(i12) } == 1 {
                    *last_hit_slot = i12 as u16;
                    return 1;
                }
                let mut found23 = false;
                for i13 in 0..l13_len {
                    let row13 = if row13_known {
                        row_c1
                    } else {
                        // SAFETY: `i13 < l13_len` and `l13_ptr` points into the immutable arena.
                        unsafe {
                            if w <= U8_MAX_WIDTH {
                                usize::from(*l13_ptr.add(i13))
                            } else {
                                usize::from(*l13_ptr.cast::<u16>().add(i13))
                            }
                        }
                    };
                    if w <= U8_MAX_WIDTH {
                        let w23 = pt.table_mask_for_w::<W>(
                            row_c2,
                            row13,
                            &tables.rule_eval,
                            &tables.row_order,
                            build_scratch,
                            memusage,
                        );
                        if ((w23[row12 >> 6] >> (row12 & 63)) & 1) != 0 {
                            found23 = true;
                            break;
                        }
                    } else {
                        debug_assert!(i13 <= usize::from(*init_i13_slot));
                        // SAFETY: `i13 < l13_len <= tables23.len()`.
                        let table23 = if i13 == usize::from(*init_i13_slot) {
                            let t23 = pt.table_for_p::<W, PREBUILT>(
                                row_c2,
                                row13,
                                &tables.rule_eval,
                                &tables.row_order,
                                build_scratch,
                                memusage,
                            );
                            // SAFETY: `i13 < l13_len <= tables23.len()`.
                            unsafe {
                                *tables23.get_unchecked_mut(i13) = t23;
                            }
                            *init_i13_slot = (i13 + 1) as u16;
                            t23
                        } else {
                            // SAFETY: `i13 < *init_i13_slot <= tables23.len()`.
                            unsafe { *tables23.get_unchecked(i13) }
                        };
                        // SAFETY: `table23` is valid and `row12 < (1 << w)`.
                        if unsafe { pt.has_row_w::<W>(table23, row12) } {
                            found23 = true;
                            break;
                        }
                    }
                }
                if w <= U8_MAX_WIDTH {
                    *table22_slot = DEAD_TABLE_PTR;
                    *unmerged_slot -= 1;
                    if found23 {
                        for k in 0..mask_u64s {
                            valid11[k] |= t22_mask[k];
                        }
                        *last_hit_slot = i12 as u16;
                        return 1;
                    }
                    continue;
                }
                if found23 {
                    // SAFETY: `i12 < l12_len <= done_all.len()`.
                    unsafe {
                        *done_all.get_unchecked_mut(i12) = 1;
                    }
                    *last_hit_slot = i12 as u16;
                    return 1;
                }
                *table22_slot = DEAD_TABLE_PTR;
                continue;
            }

            // `DEPTH == 3 && w <= 9`: incremental `U33[i12]` bitset union + `valid11_pair` projection.
            let u33_off = i12 * mask_u64s;
            let u33 = &mut u33_all[u33_off..u33_off + mask_u64s];
            // SAFETY: `i12 < l12_len <= done_all.len()`.
            let mut done = usize::from(unsafe { *done_all.get_unchecked(i12) });

            if w <= U8_MAX_WIDTH && !use_flat_bk && !fast_bk_w7 && !fast_bk_w8 && table22.is_null()
            {
                table22 = pt.table_for_p::<W, PREBUILT>(
                    row_b2,
                    row12,
                    &tables.rule_eval,
                    &tables.row_order,
                    build_scratch,
                    memusage,
                );
                *table22_slot = table22;
            }

            if done == l13_len {
                if !BUDGETED && w <= EXT33_MAX_WIDTH && has_more_siblings {
                    let u0 = u33[0];
                    let mut rem = t22_mask[0] & !valid11[0] & !dead11[0];
                    let mut add = 0u64;
                    while rem != 0 {
                        let r11 = rem.trailing_zeros() as usize;
                        rem &= rem - 1;
                        let bk = if use_flat_bk {
                            pt.bucket_mask_flat_w::<W>(row_b2, row12, r11)
                        } else {
                            // SAFETY: `table22` is a valid pair table and `r11 < (1 << w)`.
                            unsafe { pt.bucket_mask_u64_w::<W>(table22, r11) }
                        };
                        if (bk & u0) != 0 {
                            add |= 1u64 << r11;
                        }
                    }
                    valid11[0] |= add;
                    *table22_slot = DEAD_TABLE_PTR;
                    *unmerged_slot -= 1;
                    if (add & hit11[0]) != 0 {
                        *last_hit_slot = i12 as u16;
                        return 1;
                    }
                } else if w <= 6 {
                    let u0 = u33[0];
                    let mut h = hit11[0];
                    while h != 0 {
                        let r11 = h.trailing_zeros() as usize;
                        h &= h - 1;
                        let bk = if use_flat_bk {
                            pt.bucket_mask_flat_w::<W>(row_b2, row12, r11)
                        } else {
                            // SAFETY: `table22` is a valid pair table and `r11 < (1 << w)`.
                            unsafe { pt.bucket_mask_u64_w::<W>(table22, r11) }
                        };
                        if (bk & u0) != 0 {
                            valid11[0] |= 1u64 << r11;
                            *last_hit_slot = i12 as u16;
                            return 1;
                        }
                    }
                } else if w == 7 {
                    let u0 = u33[0];
                    let u1 = u33[1];
                    let p_l3 = ((row_b2 & 15) << 7) | ((row12 & 15) << 3);
                    let p_h4 = ((row_b2 >> 2) << 9) | ((row12 >> 2) << 4);
                    for (k, &h_init) in hit11.iter().enumerate().take(2) {
                        let mut h = h_init;
                        while h != 0 {
                            let bit = h.trailing_zeros() as usize;
                            h &= h - 1;
                            let r11 = (k << 6) | bit;
                            let (bk0, bk1) = w7_bucket_mask_bases(
                                pt,
                                p_l3,
                                p_h4,
                                r11,
                                table22,
                                k,
                                t22_mask[k],
                                fast_bk_w7,
                            );
                            if ((bk0 & u0) | (bk1 & u1)) != 0 {
                                valid11[k] |= 1u64 << bit;
                                *last_hit_slot = i12 as u16;
                                return 1;
                            }
                        }
                    }
                } else if w == 8 {
                    let u = [u33[0], u33[1], u33[2], u33[3]];
                    for (k, &h_init) in hit11.iter().enumerate().take(4) {
                        let mut h = h_init;
                        let tm = t22_mask[k];
                        while h != 0 {
                            let bit = h.trailing_zeros() as usize;
                            h &= h - 1;
                            let r11 = (k << 6) | bit;
                            let hit = if fast_bk_w8 {
                                let bk = pt.kronecker_bkmask_w8(row_b2, row12, r11);
                                ((bk[0] & u[0]) | (bk[1] & u[1]) | (bk[2] & u[2]) | (bk[3] & u[3]))
                                    != 0
                            } else {
                                // SAFETY: `table22` is a valid `w == 8` table and `r11` bit
                                // is set in `tm`.
                                let l22 = unsafe {
                                    pt.bucket_entries_u8_nonempty_w8(table22, r11, k, tm)
                                };
                                let mut hit = false;
                                for &r22 in l22 {
                                    let r = usize::from(r22);
                                    if ((u[r >> 6] >> (r & 63)) & 1) != 0 {
                                        hit = true;
                                        break;
                                    }
                                }
                                hit
                            };
                            if hit {
                                valid11[k] |= 1u64 << bit;
                                *last_hit_slot = i12 as u16;
                                return 1;
                            }
                        }
                    }
                } else {
                    // SAFETY: `list11_ptr..list11_ptr + len11` points into the immutable arena.
                    let list11 =
                        unsafe { std::slice::from_raw_parts(list11_ptr.cast::<u16>(), len11) };
                    for &r11 in list11 {
                        // SAFETY: `table22` is a valid pair table and `r11 < (1 << w)`.
                        let l22 =
                            unsafe { pt.bucket_entries_u16_w::<W>(table22, usize::from(r11)) };
                        for &r22 in l22 {
                            let r = usize::from(r22);
                            if ((u33[(r >> 6) & (mask_u64s - 1)] >> (r & 63)) & 1) != 0 {
                                *last_hit_slot = i12 as u16;
                                return 1;
                            }
                        }
                    }
                }
                if BUDGETED && work > budget {
                    return -1;
                }
                continue;
            }

            let mut mask22 = [0u64; 8];
            if w <= 6 {
                let mut m0 = 0u64;
                let mut h = hit11[0];
                while h != 0 {
                    let r11 = h.trailing_zeros() as usize;
                    h &= h - 1;
                    m0 |= if use_flat_bk {
                        pt.bucket_mask_flat_w::<W>(row_b2, row12, r11)
                    } else {
                        // SAFETY: `table22` is a valid pair table and `r11 < (1 << w)`.
                        unsafe { pt.bucket_mask_u64_w::<W>(table22, r11) }
                    };
                }
                mask22[0] = m0;
            } else if w == 7 {
                let mut m0 = 0u64;
                let mut m1 = 0u64;
                let p_l3 = ((row_b2 & 15) << 7) | ((row12 & 15) << 3);
                let p_h4 = ((row_b2 >> 2) << 9) | ((row12 >> 2) << 4);
                for (k, &h_init) in hit11.iter().enumerate().take(2) {
                    let mut h = h_init;
                    while h != 0 {
                        let r11 = (k << 6) | (h.trailing_zeros() as usize);
                        h &= h - 1;
                        let (bk0, bk1) = w7_bucket_mask_bases(
                            pt,
                            p_l3,
                            p_h4,
                            r11,
                            table22,
                            k,
                            t22_mask[k],
                            fast_bk_w7,
                        );
                        m0 |= bk0;
                        m1 |= bk1;
                    }
                }
                mask22[0] = m0;
                mask22[1] = m1;
            } else if w == U8_MAX_WIDTH {
                for k in 0..mask_u64s {
                    let mut h = hit11[k];
                    let tm = t22_mask[k];
                    while h != 0 {
                        let r11 = (k << 6) | (h.trailing_zeros() as usize);
                        h &= h - 1;
                        if fast_bk_w8 {
                            let bk = pt.kronecker_bkmask_w8(row_b2, row12, r11);
                            for j in 0..4 {
                                mask22[j] |= bk[j];
                            }
                        } else {
                            // SAFETY: `table22` is a valid `w == 8` table and `r11` bit
                            // is set in `tm`.
                            let l22 =
                                unsafe { pt.bucket_entries_u8_nonempty_w8(table22, r11, k, tm) };
                            for &r22 in l22 {
                                let r = usize::from(r22);
                                mask22[(r >> 6) & 3] |= 1u64 << (r & 63);
                            }
                        }
                    }
                }
            } else {
                let mut any_r22 = false;
                // SAFETY: `list11_ptr..list11_ptr + len11` points into the immutable arena.
                let list11 = unsafe { std::slice::from_raw_parts(list11_ptr.cast::<u16>(), len11) };
                for &r11 in list11 {
                    // SAFETY: `table22` is a valid pair table and `r11 < (1 << w)`.
                    let l22 = unsafe { pt.bucket_entries_u16_w::<W>(table22, usize::from(r11)) };
                    if !l22.is_empty() {
                        any_r22 = true;
                        for &r22 in l22 {
                            let r = usize::from(r22);
                            mask22[(r >> 6) & (mask_u64s - 1)] |= 1u64 << (r & 63);
                        }
                    }
                }
                if BUDGETED {
                    work += len11 as i64;
                }
                if !any_r22 {
                    continue;
                }
            }

            if done == usize::from(u16::MAX) {
                for word in u33.iter_mut().take(mask_u64s) {
                    *word = 0;
                }
                done = 0;
            } else {
                let mut hit = 0u64;
                for k in 0..mask_u64s {
                    hit |= mask22[k] & u33[k];
                }
                if hit != 0 {
                    if w <= 6 && (hit11[0] & hit11[0].wrapping_sub(1)) == 0 {
                        valid11[0] |= hit11[0];
                    } else if w == 7
                        && ((hit11[0] == 0 && (hit11[1] & hit11[1].wrapping_sub(1)) == 0)
                            || (hit11[1] == 0 && (hit11[0] & hit11[0].wrapping_sub(1)) == 0))
                    {
                        valid11[0] |= hit11[0];
                        valid11[1] |= hit11[1];
                    }
                    *last_hit_slot = i12 as u16;
                    return 1;
                }
            }

            while done < l13_len {
                let i13 = done;
                done += 1;
                let m23_word = if use_t23_masks {
                    // SAFETY: `i13 * mask_u64s + (row12 >> 6) < l13_len * mask_u64s`.
                    let m =
                        unsafe { *t23_masks_pair.get_unchecked(i13 * mask_u64s + (row12 >> 6)) };
                    if ((m >> (row12 & 63)) & 1) == 0 {
                        continue;
                    }
                    m
                } else {
                    0u64
                };
                let row13 = if row13_known {
                    row_c1
                } else {
                    // SAFETY: `i13 < l13_len` and `l13_ptr` points into the immutable arena.
                    unsafe {
                        if w <= U8_MAX_WIDTH {
                            usize::from(*l13_ptr.add(i13))
                        } else {
                            usize::from(*l13_ptr.cast::<u16>().add(i13))
                        }
                    }
                };
                if w <= EXT33_MAX_WIDTH {
                    let w33 = pt.ext33_for_w::<W>(
                        row_c2,
                        row13,
                        row12,
                        &tables.rule_eval,
                        &tables.row_order,
                        build_scratch,
                        memusage,
                    );
                    u33[0] |= w33;
                    if (mask22[0] & w33) != 0 {
                        // SAFETY: `i12 < l12_len <= done_all.len()`.
                        unsafe {
                            *done_all.get_unchecked_mut(i12) = done as u16;
                        }
                        if (hit11[0] & hit11[0].wrapping_sub(1)) == 0 {
                            valid11[0] |= hit11[0];
                        }
                        *last_hit_slot = i12 as u16;
                        return 1;
                    }
                    if BUDGETED {
                        work += 1;
                        if work > budget {
                            // SAFETY: `i12 < l12_len <= done_all.len()`.
                            unsafe {
                                *done_all.get_unchecked_mut(i12) = done as u16;
                            }
                            return -1;
                        }
                    }
                    continue;
                }
                if w <= U8_MAX_WIDTH {
                    let table23 = pt.table_for_p::<W, PREBUILT>(
                        row_c2,
                        row13,
                        &tables.rule_eval,
                        &tables.row_order,
                        build_scratch,
                        memusage,
                    );
                    // SAFETY: `table23` is valid and `row12` bit is set in `t23_masks_pair[i13]`.
                    let list23 = unsafe {
                        if w == U8_MAX_WIDTH {
                            pt.bucket_entries_u8_nonempty_w8(table23, row12, row12 >> 6, m23_word)
                        } else {
                            pt.bucket_entries_u8_w::<W>(table23, row12)
                        }
                    };
                    let last23 = list23.len().wrapping_sub(1);
                    for (i23, &r23) in list23.iter().enumerate() {
                        let w33 = pt.table_mask_only_p::<W, PREBUILT>(
                            row13,
                            usize::from(r23),
                            &tables.rule_eval,
                            &tables.row_order,
                            build_scratch,
                            memusage,
                        );
                        let mut new_hit = 0u64;
                        for k in 0..mask_u64s {
                            u33[k] |= w33[k];
                            new_hit |= mask22[k] & w33[k];
                        }
                        if new_hit != 0 {
                            // SAFETY: `i12 < l12_len <= done_all.len()`.
                            unsafe {
                                *done_all.get_unchecked_mut(i12) = if i23 == last23 {
                                    (i13 + 1) as u16
                                } else {
                                    i13 as u16
                                };
                            }
                            if w <= 6 && (hit11[0] & hit11[0].wrapping_sub(1)) == 0 {
                                valid11[0] |= hit11[0];
                            } else if w == 7
                                && ((hit11[0] == 0 && (hit11[1] & hit11[1].wrapping_sub(1)) == 0)
                                    || (hit11[1] == 0
                                        && (hit11[0] & hit11[0].wrapping_sub(1)) == 0))
                            {
                                valid11[0] |= hit11[0];
                                valid11[1] |= hit11[1];
                            }
                            *last_hit_slot = i12 as u16;
                            return 1;
                        }
                        if BUDGETED {
                            work += mask_u64s as i64;
                            if work > budget {
                                // SAFETY: `i12 < l12_len <= done_all.len()`.
                                unsafe {
                                    *done_all.get_unchecked_mut(i12) = if i23 == last23 {
                                        (i13 + 1) as u16
                                    } else {
                                        i13 as u16
                                    };
                                }
                                return -1;
                            }
                        }
                    }
                } else {
                    debug_assert!(i13 <= usize::from(*init_i13_slot));
                    // SAFETY: `i13 < l13_len <= tables23.len()`.
                    let table23 = if i13 == usize::from(*init_i13_slot) {
                        let t23 = pt.table_for_p::<W, PREBUILT>(
                            row_c2,
                            row13,
                            &tables.rule_eval,
                            &tables.row_order,
                            build_scratch,
                            memusage,
                        );
                        // SAFETY: `i13 < l13_len <= tables23.len()`.
                        unsafe {
                            *tables23.get_unchecked_mut(i13) = t23;
                        }
                        *init_i13_slot = (i13 + 1) as u16;
                        t23
                    } else {
                        // SAFETY: `i13 < *init_i13_slot <= tables23.len()`.
                        unsafe { *tables23.get_unchecked(i13) }
                    };
                    // SAFETY: `table23` is valid and `row12 < (1 << w)`.
                    let list23 = unsafe { pt.bucket_entries_u16_w::<W>(table23, row12) };
                    let last23 = list23.len().wrapping_sub(1);
                    for (i23, &r23) in list23.iter().enumerate() {
                        let table33 = pt.table_for_p::<W, PREBUILT>(
                            row13,
                            usize::from(r23),
                            &tables.rule_eval,
                            &tables.row_order,
                            build_scratch,
                            memusage,
                        );
                        let mut new_hit = 0u64;
                        for k in 0..mask_u64s {
                            // SAFETY: `table33` is valid and `k < mask_u64s`.
                            let w33 = unsafe { pt.table_mask_u64(table33, k) };
                            u33[k] |= w33;
                            new_hit |= mask22[k] & w33;
                        }
                        if new_hit != 0 {
                            // SAFETY: `i12 < l12_len <= done_all.len()`.
                            unsafe {
                                *done_all.get_unchecked_mut(i12) = if i23 == last23 {
                                    (i13 + 1) as u16
                                } else {
                                    i13 as u16
                                };
                            }
                            *last_hit_slot = i12 as u16;
                            return 1;
                        }
                        if BUDGETED {
                            work += mask_u64s as i64;
                            if work > budget {
                                // SAFETY: `i12 < l12_len <= done_all.len()`.
                                unsafe {
                                    *done_all.get_unchecked_mut(i12) = if i23 == last23 {
                                        (i13 + 1) as u16
                                    } else {
                                        i13 as u16
                                    };
                                }
                                return -1;
                            }
                        }
                    }
                }
            }
            // SAFETY: `i12 < l12_len <= done_all.len()`.
            unsafe {
                *done_all.get_unchecked_mut(i12) = done as u16;
            }
            let mut any_u33 = 0u64;
            for &word in u33.iter().take(mask_u64s) {
                any_u33 |= word;
            }
            if any_u33 == 0 {
                *table22_slot = DEAD_TABLE_PTR;
                if w <= U8_MAX_WIDTH {
                    *unmerged_slot -= 1;
                }
            } else if !BUDGETED && w <= EXT33_MAX_WIDTH && has_more_siblings {
                // Eager `valid11_pair` projection for `W <= 5` (at most 32 buckets, 1-load flat
                // `bucket_mask_flat_w`), then retire `i12` permanently for this level.
                let u0 = u33[0];
                let mut rem = t22_mask[0] & !valid11[0] & !dead11[0] & !mask11[0];
                let mut add = 0u64;
                while rem != 0 {
                    let r11 = rem.trailing_zeros() as usize;
                    rem &= rem - 1;
                    let bk = if use_flat_bk {
                        pt.bucket_mask_flat_w::<W>(row_b2, row12, r11)
                    } else {
                        // SAFETY: `table22` is a valid pair table and `r11 < (1 << w)`.
                        unsafe { pt.bucket_mask_u64_w::<W>(table22, r11) }
                    };
                    if (bk & u0) != 0 {
                        add |= 1u64 << r11;
                    }
                }
                valid11[0] |= add;
                *table22_slot = DEAD_TABLE_PTR;
                *unmerged_slot -= 1;
            }
        }
        if w <= U8_MAX_WIDTH {
            for k in 0..mask_u64s {
                dead11[k] |= mask11[k];
            }
        }
        return 0;
    }

    // `DEPTH == 3 && w >= 10` pair mode fallback (`u16` arena entries).
    if scratch.la_lists22_pair.len() < scratch.decode_cap {
        scratch
            .la_lists22_pair
            .resize(scratch.decode_cap, (ptr::null(), 0));
    }
    let la_lists22_pair = scratch.la_lists22_pair.as_mut_slice();
    let tables23 = lvl.tables23_pair.as_mut_slice();
    let init_i12_slot = &mut lvl.init_i12;
    let init_i13_slot = &mut lvl.init_i13;
    // SAFETY: `list11_ptr..list11_ptr + len11` points into the immutable `PairTables` arena.
    let list11 = unsafe { std::slice::from_raw_parts(list11_ptr.cast::<u16>(), len11) };
    // SAFETY: `l12_ptr..l12_ptr + l12_len` points into the immutable `PairTables` arena.
    let list12 = unsafe { std::slice::from_raw_parts(l12_ptr.cast::<u16>(), l12_len) };

    let mut work = 0i64;
    for (i12, &r12_u16) in list12.iter().enumerate() {
        debug_assert!(i12 <= usize::from(*init_i12_slot));
        // SAFETY: `i12 < l12_len <= lvl.tables22_pair.len()`.
        let table22_slot = unsafe { lvl.tables22_pair.get_unchecked_mut(i12) };
        let mut table22 = if i12 == usize::from(*init_i12_slot) {
            *init_i12_slot = (i12 + 1) as u16;
            *table22_slot = ptr::null();
            ptr::null()
        } else {
            *table22_slot
        };
        if table22 == DEAD_TABLE_PTR {
            continue;
        }
        let row12 = usize::from(r12_u16);
        if table22.is_null() {
            table22 = pt.table_for_p::<W, PREBUILT>(
                row_b2,
                row12,
                &tables.rule_eval,
                &tables.row_order,
                build_scratch,
                memusage,
            );
            *table22_slot = table22;
        }

        let mut num_lists = 0usize;
        let mut used = 0i64;
        for &r11 in list11 {
            // SAFETY: `table22` is valid and `r11 < (1 << w)`.
            let l22 = unsafe { pt.bucket_entries_u16_w::<W>(table22, usize::from(r11)) };
            if !l22.is_empty() {
                debug_assert!(num_lists < la_lists22_pair.len());
                // SAFETY: `list11.len() <= decode_cap == la_lists22_pair.len()`.
                unsafe {
                    *la_lists22_pair.get_unchecked_mut(num_lists) =
                        (l22.as_ptr().cast::<u8>(), l22.len());
                }
                num_lists += 1;
                used += l22.len() as i64;
            }
        }
        if BUDGETED {
            work += len11 as i64;
        }
        if num_lists == 0 {
            continue;
        }

        let lists22 = &la_lists22_pair[..num_lists];
        let mut any_list23 = false;
        for i13 in 0..l13_len {
            let row13 = if row13_known {
                row_c1
            } else {
                // SAFETY: `i13 < l13_len` and `l13_ptr` points into the immutable arena.
                usize::from(unsafe { *l13_ptr.cast::<u16>().add(i13) })
            };
            debug_assert!(i13 <= usize::from(*init_i13_slot));
            // SAFETY: `i13 < l13_len <= tables23.len()`.
            let table23 = if i13 == usize::from(*init_i13_slot) {
                let t23 = pt.table_for_p::<W, PREBUILT>(
                    row_c2,
                    row13,
                    &tables.rule_eval,
                    &tables.row_order,
                    build_scratch,
                    memusage,
                );
                // SAFETY: `i13 < l13_len <= tables23.len()`.
                unsafe {
                    *tables23.get_unchecked_mut(i13) = t23;
                }
                *init_i13_slot = (i13 + 1) as u16;
                t23
            } else {
                // SAFETY: `i13 < *init_i13_slot <= tables23.len()`.
                unsafe { *tables23.get_unchecked(i13) }
            };
            // SAFETY: `table23` is valid and `row12 < (1 << w)`.
            let list23 = unsafe { pt.bucket_entries_u16_w::<W>(table23, row12) };
            if list23.is_empty() {
                continue;
            }
            any_list23 = true;
            for &r23 in list23 {
                let table33 = pt.table_for_p::<W, PREBUILT>(
                    row13,
                    usize::from(r23),
                    &tables.rule_eval,
                    &tables.row_order,
                    build_scratch,
                    memusage,
                );
                for &(l22_ptr, l22_len) in lists22 {
                    // SAFETY: `l22_ptr..l22_ptr + l22_len` points into the immutable arena.
                    let slice =
                        unsafe { std::slice::from_raw_parts(l22_ptr.cast::<u16>(), l22_len) };
                    for &r22 in slice {
                        // SAFETY: `table33` is valid and `r22 < (1 << w)`.
                        if unsafe { pt.has_row_w::<W>(table33, usize::from(r22)) } {
                            return 1;
                        }
                    }
                }
                if BUDGETED {
                    work += used;
                    if work > budget {
                        return -1;
                    }
                }
            }
        }
        if !any_list23 {
            *table22_slot = DEAD_TABLE_PTR;
        }
    }
    0
}

/// Unified `triple_off == period` (`c/3`) pair-table lookahead (`W != 0` specialized, `W == 0`
/// dynamic; `DEPTH in {1, 2, 3}`; `BUDGETED` for hybrid). Uses `init_i12` watermark (zero `memset`).
#[allow(clippy::too_many_arguments)]
fn look_ahead_c3_pair_w<
    const W: usize,
    const DEPTH: u8,
    const BUDGETED: bool,
    const PREBUILT: bool,
>(
    tables: &Tables,
    phases: &Phases,
    budget: i64,
    scratch: &mut WorkerScratch,
    memusage: &AtomicI64,
    path_rows: &[Row],
    cand_row: usize,
    row_phase: usize,
) -> i32 {
    let w = eff_w::<W>(tables.width);
    let pt: &PairTables = tables.pair.as_ref().expect("pair tables");
    scratch.ensure_la_level(cand_row);
    // SAFETY: `ensure_la_level(cand_row)` guarantees `cand_row < scratch.la_levels.len()`.
    let lvl = unsafe { scratch.la_levels.get_unchecked_mut(cand_row) };
    let build_scratch = &mut scratch.build_scratch;

    if !lvl.built0 {
        let p = phases.period;
        let f = phases.fwd_off[row_phase];
        let d = phases.double_off[row_phase];
        let t = phases.triple_off[row_phase];
        let row_a1 = usize::from(path_rows[cand_row - p - f]);
        let row_a2 = usize::from(path_rows[cand_row - f]);
        let row_b1 = usize::from(path_rows[cand_row - p - d]);
        let row_b2 = usize::from(path_rows[cand_row - d]);
        let row_c2 = usize::from(path_rows[cand_row - t]);
        let t11 = if (w <= EXT33_MAX_WIDTH && (PREBUILT || pt.is_prebuilt()))
            || (w == 7 && (PREBUILT || pt.has_w7_bkmask()))
            || (w == U8_MAX_WIDTH && (PREBUILT || pt.has_w8_bkmask()))
        {
            ptr::null()
        } else {
            pt.table_for_p::<W, PREBUILT>(
                row_a1,
                row_a2,
                &tables.rule_eval,
                &tables.row_order,
                build_scratch,
                memusage,
            )
        };
        lvl.row13_known = true;
        lvl.row_a1 = row_a1 as u16;
        lvl.row_a2 = row_a2 as u16;
        lvl.row_b1 = row_b1 as u16;
        lvl.row_b2 = row_b2 as u16;
        lvl.row_c2 = row_c2 as u16;
        if w == 7 {
            let p_l = ((row_a1 & 15) << 4) | (row_a2 & 15);
            let p_h = ((row_a1 >> 2) << 5) | (row_a2 >> 2);
            lvl.bk_l_base = p_l << 3;
            lvl.bk_h_base = p_h << 4;
            let m = pt.table_mask_only_p::<7, PREBUILT>(
                row_a1,
                row_a2,
                &tables.rule_eval,
                &tables.row_order,
                build_scratch,
                memusage,
            );
            lvl.w7_t11 = [m[0], m[1]];
        }
        lvl.table11_pair = t11;
        lvl.built0 = true;
    }

    let table11 = lvl.table11_pair;
    let cand = usize::from(path_rows[cand_row]);
    let mut mask11 = [0u64; 4];
    // SAFETY: `table11` came from `pt.table_for_w::<W>` and `cand < (1 << w)`.
    let (list11_ptr, len11) = unsafe {
        if w <= 6 {
            let row_a1 = usize::from(lvl.row_a1);
            let row_a2 = usize::from(lvl.row_a2);
            let m0 = if w <= EXT33_MAX_WIDTH && (PREBUILT || pt.is_prebuilt()) {
                pt.bucket_mask_flat_w::<W>(row_a1, row_a2, cand)
            } else {
                pt.bucket_mask_u64_w::<W>(table11, cand)
            };
            if m0 == 0 {
                return 0;
            }
            mask11[0] = m0;
            (ptr::null(), m0.count_ones() as usize)
        } else if w == 7 {
            let (m0, m1) = if PREBUILT || pt.has_w7_bkmask() {
                let bit = 1u64 << (cand & 63);
                if (lvl.w7_t11[cand >> 6] & bit) == 0 {
                    return 0;
                }
                pt.kronecker_bkmask_w7_bases(lvl.bk_l_base, lvl.bk_h_base, cand)
            } else {
                let s = pt.bucket_entries_u8_w::<7>(table11, cand);
                let mut m0 = 0u64;
                let mut m1 = 0u64;
                for &r11 in s {
                    let bit = 1u64 << (r11 & 63);
                    let hi = 0u64.wrapping_sub(u64::from(r11 >> 6));
                    m0 |= bit & !hi;
                    m1 |= bit & hi;
                }
                if (m0 | m1) == 0 {
                    return 0;
                }
                (m0, m1)
            };
            mask11[0] = m0;
            mask11[1] = m1;
            (ptr::null(), (m0.count_ones() + m1.count_ones()) as usize)
        } else if w == U8_MAX_WIDTH && (PREBUILT || pt.has_w8_bkmask()) {
            let m = pt.kronecker_bkmask_w8(usize::from(lvl.row_a1), usize::from(lvl.row_a2), cand);
            if (m[0] | m[1] | m[2] | m[3]) == 0 {
                return 0;
            }
            mask11 = m;
            (
                ptr::null(),
                (m[0].count_ones() + m[1].count_ones() + m[2].count_ones() + m[3].count_ones())
                    as usize,
            )
        } else if w <= U8_MAX_WIDTH {
            let s = pt.bucket_entries_u8_w::<W>(table11, cand);
            if s.is_empty() {
                return 0;
            }
            (s.as_ptr(), s.len())
        } else {
            let s = pt.bucket_entries_u16_w::<W>(table11, cand);
            if s.is_empty() {
                return 0;
            }
            (s.as_ptr().cast::<u8>(), s.len())
        }
    };

    if !lvl.built1 {
        let row_b1 = usize::from(lvl.row_b1);
        let row_b2 = usize::from(lvl.row_b2);
        let row_a2 = usize::from(lvl.row_a2);
        let tb = pt.table_for_p::<W, PREBUILT>(
            row_b1,
            row_b2,
            &tables.rule_eval,
            &tables.row_order,
            build_scratch,
            memusage,
        );
        // SAFETY: `tb` came from `pt.table_for_w::<W>` and `row_a2 < (1 << w)`.
        let l12_pair = unsafe {
            if w <= U8_MAX_WIDTH {
                let s = pt.bucket_entries_u8_w::<W>(tb, row_a2);
                (s.as_ptr(), s.len())
            } else {
                let s = pt.bucket_entries_u16_w::<W>(tb, row_a2);
                (s.as_ptr().cast::<u8>(), s.len())
            }
        };
        lvl.list12_pair = l12_pair;
        if lvl.tables22_pair.len() < l12_pair.1 {
            lvl.tables22_pair.resize(l12_pair.1, ptr::null());
        }
        lvl.init_i12 = 0;
        lvl.last_hit_i12 = 0;
        if DEPTH >= 2 {
            if w <= 6 {
                let m12 = if w <= EXT33_MAX_WIDTH && (PREBUILT || pt.is_prebuilt()) {
                    pt.bucket_mask_flat_w::<W>(row_b1, row_b2, row_a2)
                } else {
                    // SAFETY: `tb` is valid and `row_a2 < (1 << w)`.
                    unsafe { pt.bucket_mask_u64_w::<W>(tb, row_a2) }
                };
                lvl.mask12_bits = [m12, 0, 0, 0];
            } else if w <= U8_MAX_WIDTH {
                let mask_u64s = pair_mask_u64s(w);
                let mut m12 = [0u64; 4];
                // SAFETY: `l12_pair` points into the immutable `PairTables` arena.
                let s12 = unsafe { std::slice::from_raw_parts(l12_pair.0, l12_pair.1) };
                for &r12 in s12 {
                    let r = usize::from(r12);
                    m12[(r >> 6) & (mask_u64s - 1)] |= 1u64 << (r & 63);
                }
                lvl.mask12_bits = m12;
            }
        }
        lvl.built1 = true;
    }

    let row_b2 = usize::from(lvl.row_b2);
    let row_c2 = usize::from(lvl.row_c2);
    let (l12_ptr, l12_len) = lvl.list12_pair;
    if l12_len == 0 {
        return 0;
    }

    let mask_u64s = pair_mask_u64s(w);
    let mut t23_mask_cached = [0u64; 4];
    let mut table23 = if DEPTH == 1 {
        ptr::null()
    } else if w <= U8_MAX_WIDTH {
        let t23_mask = pt.table_mask_only_p::<W, PREBUILT>(
            row_c2,
            cand,
            &tables.rule_eval,
            &tables.row_order,
            build_scratch,
            memusage,
        );
        t23_mask_cached = t23_mask;
        let mut any12 = 0u64;
        for k in 0..mask_u64s {
            any12 |= lvl.mask12_bits[k] & t23_mask[k];
        }
        if any12 == 0 {
            return 0;
        }
        ptr::null()
    } else {
        pt.table_for_p::<W, PREBUILT>(
            row_c2,
            cand,
            &tables.rule_eval,
            &tables.row_order,
            build_scratch,
            memusage,
        )
    };

    if w == U8_MAX_WIDTH && !(PREBUILT || pt.has_w8_bkmask()) {
        // SAFETY: `list11_ptr..list11_ptr + len11` points into the immutable arena.
        let list11 = unsafe { std::slice::from_raw_parts(list11_ptr, len11) };
        for &r11 in list11 {
            let r = usize::from(r11);
            mask11[(r >> 6) & 3] |= 1u64 << (r & 63);
        }
    }

    // O31b+: For `c/3` with `W <= U8_MAX_WIDTH` (`W <= 8`) and `DEPTH == 3`, bit-scan ONLY
    // `hit12 = mask12_bits & t23_mask_cached` and use pure `table_mask_only_w` (zero wasted
    // `build_table` for `table33` or non-matching `table22`/`table23`).
    if DEPTH == 3 && w <= U8_MAX_WIDTH {
        let use_flat_bk = w <= EXT33_MAX_WIDTH && (PREBUILT || pt.is_prebuilt());
        let fast_bk_w7 = w == 7 && (PREBUILT || pt.has_w7_bkmask());
        let fast_bk_w8 = w == U8_MAX_WIDTH && (PREBUILT || pt.has_w8_bkmask());
        let mut work = 0i64;
        for k12 in 0..mask_u64s {
            let mut h12 = lvl.mask12_bits[k12] & t23_mask_cached[k12];
            while h12 != 0 {
                let row12 = (k12 << 6) | (h12.trailing_zeros() as usize);
                h12 &= h12 - 1;
                let t22_mask = pt.table_mask_only_p::<W, PREBUILT>(
                    row_b2,
                    row12,
                    &tables.rule_eval,
                    &tables.row_order,
                    build_scratch,
                    memusage,
                );
                let mut any11 = 0u64;
                let mut hit11 = [0u64; 4];
                for k in 0..mask_u64s {
                    let h = mask11[k] & t22_mask[k];
                    hit11[k] = h;
                    any11 |= h;
                }
                if BUDGETED {
                    work += len11 as i64;
                }
                if any11 == 0 {
                    continue;
                }
                if w <= EXT33_MAX_WIDTH {
                    let u0 = pt.ext33_for_w::<W>(
                        row_c2,
                        cand,
                        row12,
                        &tables.rule_eval,
                        &tables.row_order,
                        build_scratch,
                        memusage,
                    );
                    if u0 != 0 {
                        let table22 = if use_flat_bk {
                            ptr::null()
                        } else {
                            pt.table_for_p::<W, PREBUILT>(
                                row_b2,
                                row12,
                                &tables.rule_eval,
                                &tables.row_order,
                                build_scratch,
                                memusage,
                            )
                        };
                        let mut h = hit11[0];
                        while h != 0 {
                            let r11 = h.trailing_zeros() as usize;
                            h &= h - 1;
                            let bk = if use_flat_bk {
                                pt.bucket_mask_flat_w::<W>(row_b2, row12, r11)
                            } else {
                                // SAFETY: `table22` is valid and `r11 < (1 << w)`.
                                unsafe { pt.bucket_mask_u64_w::<W>(table22, r11) }
                            };
                            if (bk & u0) != 0 {
                                return 1;
                            }
                        }
                    }
                    if BUDGETED {
                        work += 1;
                        if work > budget {
                            return -1;
                        }
                    }
                } else {
                    let table22 = if fast_bk_w7 || fast_bk_w8 {
                        ptr::null()
                    } else {
                        pt.table_for_p::<W, PREBUILT>(
                            row_b2,
                            row12,
                            &tables.rule_eval,
                            &tables.row_order,
                            build_scratch,
                            memusage,
                        )
                    };
                    let mut mask22 = [0u64; 4];
                    if w <= 6 {
                        let mut m0 = 0u64;
                        let mut h = hit11[0];
                        while h != 0 {
                            let r11 = h.trailing_zeros() as usize;
                            h &= h - 1;
                            // SAFETY: `table22` is valid and `r11 < (1 << w)`.
                            m0 |= unsafe { pt.bucket_mask_u64_w::<W>(table22, r11) };
                        }
                        mask22[0] = m0;
                    } else if w == 7 {
                        let mut m0 = 0u64;
                        let mut m1 = 0u64;
                        let p_l3 = ((row_b2 & 15) << 7) | ((row12 & 15) << 3);
                        let p_h4 = ((row_b2 >> 2) << 9) | ((row12 >> 2) << 4);
                        for (k, &h_init) in hit11.iter().enumerate().take(2) {
                            let mut h = h_init;
                            while h != 0 {
                                let r11 = (k << 6) | (h.trailing_zeros() as usize);
                                h &= h - 1;
                                let (bk0, bk1) = w7_bucket_mask_bases(
                                    pt,
                                    p_l3,
                                    p_h4,
                                    r11,
                                    table22,
                                    k,
                                    t22_mask[k],
                                    fast_bk_w7,
                                );
                                m0 |= bk0;
                                m1 |= bk1;
                            }
                        }
                        mask22[0] = m0;
                        mask22[1] = m1;
                    } else {
                        for k in 0..4 {
                            let mut h = hit11[k];
                            let tm = t22_mask[k];
                            while h != 0 {
                                let r11 = (k << 6) | (h.trailing_zeros() as usize);
                                h &= h - 1;
                                if fast_bk_w8 {
                                    let bk = pt.kronecker_bkmask_w8(row_b2, row12, r11);
                                    for j in 0..4 {
                                        mask22[j] |= bk[j];
                                    }
                                } else {
                                    // SAFETY: `table22` is valid `w == 8` and `r11` bit is
                                    // set in `tm`.
                                    let l22 = unsafe {
                                        pt.bucket_entries_u8_nonempty_w8(table22, r11, k, tm)
                                    };
                                    for &r22 in l22 {
                                        let r = usize::from(r22);
                                        mask22[(r >> 6) & 3] |= 1u64 << (r & 63);
                                    }
                                }
                            }
                        }
                    }
                    if table23.is_null() {
                        table23 = pt.table_for_p::<W, PREBUILT>(
                            row_c2,
                            cand,
                            &tables.rule_eval,
                            &tables.row_order,
                            build_scratch,
                            memusage,
                        );
                    }
                    // SAFETY: `table23` is valid and `row12` bit is set in `t23_mask_cached`.
                    let list23 = unsafe {
                        if w == U8_MAX_WIDTH {
                            pt.bucket_entries_u8_nonempty_w8(
                                table23,
                                row12,
                                k12,
                                t23_mask_cached[k12],
                            )
                        } else {
                            pt.bucket_entries_u8_w::<W>(table23, row12)
                        }
                    };
                    for &r23 in list23 {
                        let w33 = pt.table_mask_only_p::<W, PREBUILT>(
                            cand,
                            usize::from(r23),
                            &tables.rule_eval,
                            &tables.row_order,
                            build_scratch,
                            memusage,
                        );
                        let mut hit = 0u64;
                        for k in 0..mask_u64s {
                            hit |= mask22[k] & w33[k];
                        }
                        if hit != 0 {
                            return 1;
                        }
                        if BUDGETED {
                            work += mask_u64s as i64;
                            if work > budget {
                                return -1;
                            }
                        }
                    }
                }
            }
        }
        return 0;
    }

    if DEPTH == 1 || DEPTH == 2 || w <= 9 {
        let last_hit_slot = &mut lvl.last_hit_i12;
        let init_i12_slot = &mut lvl.init_i12;
        let fast_bk_w7 = w == 7 && (PREBUILT || pt.has_w7_bkmask());
        let mut work = 0i64;
        let start_hint = usize::from(*last_hit_slot).min(l12_len - 1);
        for step in 0..l12_len {
            let i12 = if step == 0 {
                start_hint
            } else if step <= start_hint {
                step - 1
            } else {
                step
            };
            debug_assert!(i12 <= usize::from(*init_i12_slot));
            // SAFETY: `i12 < l12_len <= lvl.tables22_pair.len()`.
            let table22_slot = unsafe { lvl.tables22_pair.get_unchecked_mut(i12) };
            let mut table22 = if i12 == usize::from(*init_i12_slot) {
                *init_i12_slot = (i12 + 1) as u16;
                *table22_slot = ptr::null();
                ptr::null()
            } else {
                *table22_slot
            };
            // SAFETY: `i12 < l12_len` and `l12_ptr` points into the immutable arena.
            let row12 = unsafe {
                if w <= U8_MAX_WIDTH {
                    usize::from(*l12_ptr.add(i12))
                } else {
                    usize::from(*l12_ptr.cast::<u16>().add(i12))
                }
            };
            let (list23_ptr, len23) = if DEPTH == 1 {
                (ptr::null(), 0usize)
            } else if DEPTH == 2 {
                if w <= U8_MAX_WIDTH {
                    if ((t23_mask_cached[row12 >> 6] >> (row12 & 63)) & 1) == 0 {
                        continue;
                    }
                } else {
                    // SAFETY: `table23` is valid and `row12 < (1 << w)`.
                    if !unsafe { pt.has_row_w::<W>(table23, row12) } {
                        continue;
                    }
                }
                (ptr::null(), 1usize)
            } else {
                // SAFETY: `table23` is valid and `row12 < (1 << w)`.
                unsafe {
                    if w <= U8_MAX_WIDTH {
                        let s = pt.bucket_entries_u8_w::<W>(table23, row12);
                        if s.is_empty() {
                            continue;
                        }
                        (s.as_ptr(), s.len())
                    } else {
                        let s = pt.bucket_entries_u16_w::<W>(table23, row12);
                        if s.is_empty() {
                            continue;
                        }
                        (s.as_ptr().cast::<u8>(), s.len())
                    }
                }
            };

            let mut mask22 = [0u64; 8];
            if w <= U8_MAX_WIDTH {
                let t22_mask = pt.table_mask_only_p::<W, PREBUILT>(
                    row_b2,
                    row12,
                    &tables.rule_eval,
                    &tables.row_order,
                    build_scratch,
                    memusage,
                );
                let mut any11 = 0u64;
                let mut hit11 = [0u64; 4];
                for k in 0..mask_u64s {
                    let h = mask11[k] & t22_mask[k];
                    hit11[k] = h;
                    any11 |= h;
                }
                if BUDGETED {
                    work += len11 as i64;
                }
                if any11 == 0 {
                    continue;
                }
                if DEPTH <= 2 {
                    *last_hit_slot = i12 as u16;
                    return 1;
                }
                if !fast_bk_w7 && table22.is_null() {
                    table22 = pt.table_for_p::<W, PREBUILT>(
                        row_b2,
                        row12,
                        &tables.rule_eval,
                        &tables.row_order,
                        build_scratch,
                        memusage,
                    );
                    *table22_slot = table22;
                }
                if w <= 6 {
                    let mut m0 = 0u64;
                    let mut h = hit11[0];
                    while h != 0 {
                        let r11 = h.trailing_zeros() as usize;
                        h &= h - 1;
                        // SAFETY: `table22` is valid and `r11 < (1 << w)`.
                        m0 |= unsafe { pt.bucket_mask_u64_w::<W>(table22, r11) };
                    }
                    mask22[0] = m0;
                } else if w == 7 {
                    let mut m0 = 0u64;
                    let mut m1 = 0u64;
                    let p_l3 = ((row_b2 & 15) << 7) | ((row12 & 15) << 3);
                    let p_h4 = ((row_b2 >> 2) << 9) | ((row12 >> 2) << 4);
                    for (k, &h_init) in hit11.iter().enumerate().take(2) {
                        let mut h = h_init;
                        while h != 0 {
                            let r11 = (k << 6) | (h.trailing_zeros() as usize);
                            h &= h - 1;
                            let (bk0, bk1) = w7_bucket_mask_bases(
                                pt,
                                p_l3,
                                p_h4,
                                r11,
                                table22,
                                k,
                                t22_mask[k],
                                fast_bk_w7,
                            );
                            m0 |= bk0;
                            m1 |= bk1;
                        }
                    }
                    mask22[0] = m0;
                    mask22[1] = m1;
                } else {
                    for k in 0..mask_u64s {
                        let mut h = hit11[k];
                        let tm = t22_mask[k];
                        while h != 0 {
                            let r11 = (k << 6) | (h.trailing_zeros() as usize);
                            h &= h - 1;
                            // SAFETY: `table22` is valid `w == 8` and `r11` bit is set in `tm`.
                            let l22 =
                                unsafe { pt.bucket_entries_u8_nonempty_w8(table22, r11, k, tm) };
                            for &r22 in l22 {
                                let r = usize::from(r22);
                                mask22[(r >> 6) & 3] |= 1u64 << (r & 63);
                            }
                        }
                    }
                }
            } else {
                if table22.is_null() {
                    table22 = pt.table_for_p::<W, PREBUILT>(
                        row_b2,
                        row12,
                        &tables.rule_eval,
                        &tables.row_order,
                        build_scratch,
                        memusage,
                    );
                    *table22_slot = table22;
                }
                // SAFETY: `list11_ptr..list11_ptr + len11` points into the immutable arena.
                let list11 = unsafe { std::slice::from_raw_parts(list11_ptr.cast::<u16>(), len11) };
                if DEPTH <= 2 {
                    for &r11 in list11 {
                        // SAFETY: `table22` is valid and `r11 < (1 << w)`.
                        if unsafe { pt.has_row_w::<W>(table22, usize::from(r11)) } {
                            *last_hit_slot = i12 as u16;
                            return 1;
                        }
                    }
                    continue;
                }
                let mut any_r22 = false;
                for &r11 in list11 {
                    // SAFETY: `table22` is valid and `r11 < (1 << w)`.
                    let l22 = unsafe { pt.bucket_entries_u16_w::<W>(table22, usize::from(r11)) };
                    if !l22.is_empty() {
                        any_r22 = true;
                        for &r22 in l22 {
                            let r = usize::from(r22);
                            mask22[(r >> 6) & (mask_u64s - 1)] |= 1u64 << (r & 63);
                        }
                    }
                }
                if BUDGETED {
                    work += len11 as i64;
                }
                if !any_r22 {
                    continue;
                }
            }

            for i23 in 0..len23 {
                // SAFETY: `i23 < len23` and `list23_ptr` points into the immutable arena.
                let r23 = unsafe {
                    if w <= U8_MAX_WIDTH {
                        usize::from(*list23_ptr.add(i23))
                    } else {
                        usize::from(*list23_ptr.cast::<u16>().add(i23))
                    }
                };
                let mut hit = 0u64;
                if w <= U8_MAX_WIDTH {
                    let w33 = pt.table_mask_for_w::<W>(
                        cand,
                        r23,
                        &tables.rule_eval,
                        &tables.row_order,
                        build_scratch,
                        memusage,
                    );
                    for k in 0..mask_u64s {
                        hit |= mask22[k] & w33[k];
                    }
                } else {
                    let table33 = pt.table_for_p::<W, PREBUILT>(
                        cand,
                        r23,
                        &tables.rule_eval,
                        &tables.row_order,
                        build_scratch,
                        memusage,
                    );
                    for (k, &m) in mask22.iter().enumerate().take(mask_u64s) {
                        // SAFETY: `table33` is valid and `k < mask_u64s`.
                        hit |= m & unsafe { pt.table_mask_u64(table33, k) };
                    }
                }
                if hit != 0 {
                    *last_hit_slot = i12 as u16;
                    return 1;
                }
                if BUDGETED {
                    work += mask_u64s as i64;
                    if work > budget {
                        return -1;
                    }
                }
            }
        }
        return 0;
    }

    // `DEPTH == 3 && w >= 10` c/3 pair fallback.
    if scratch.la_lists22_pair.len() < scratch.decode_cap {
        scratch
            .la_lists22_pair
            .resize(scratch.decode_cap, (ptr::null(), 0));
    }
    let la_lists22_pair = scratch.la_lists22_pair.as_mut_slice();
    let init_i12_slot = &mut lvl.init_i12;
    // SAFETY: `list11_ptr..list11_ptr + len11` points into the immutable arena.
    let list11 = unsafe { std::slice::from_raw_parts(list11_ptr.cast::<u16>(), len11) };
    // SAFETY: `l12_ptr..l12_ptr + l12_len` points into the immutable arena.
    let list12 = unsafe { std::slice::from_raw_parts(l12_ptr.cast::<u16>(), l12_len) };

    let mut work = 0i64;
    for (i12, &r12_u16) in list12.iter().enumerate() {
        debug_assert!(i12 <= usize::from(*init_i12_slot));
        // SAFETY: `i12 < l12_len <= lvl.tables22_pair.len()`.
        let table22_slot = unsafe { lvl.tables22_pair.get_unchecked_mut(i12) };
        let mut table22 = if i12 == usize::from(*init_i12_slot) {
            *init_i12_slot = (i12 + 1) as u16;
            *table22_slot = ptr::null();
            ptr::null()
        } else {
            *table22_slot
        };
        let row12 = usize::from(r12_u16);
        // SAFETY: `table23` is valid and `row12 < (1 << w)`.
        let list23 = unsafe { pt.bucket_entries_u16_w::<W>(table23, row12) };
        if list23.is_empty() {
            continue;
        }
        if table22.is_null() {
            table22 = pt.table_for_p::<W, PREBUILT>(
                row_b2,
                row12,
                &tables.rule_eval,
                &tables.row_order,
                build_scratch,
                memusage,
            );
            *table22_slot = table22;
        }

        let mut num_lists = 0usize;
        let mut used = 0i64;
        for &r11 in list11 {
            // SAFETY: `table22` is valid and `r11 < (1 << w)`.
            let l22 = unsafe { pt.bucket_entries_u16_w::<W>(table22, usize::from(r11)) };
            if !l22.is_empty() {
                debug_assert!(num_lists < la_lists22_pair.len());
                // SAFETY: `list11.len() <= decode_cap == la_lists22_pair.len()`.
                unsafe {
                    *la_lists22_pair.get_unchecked_mut(num_lists) =
                        (l22.as_ptr().cast::<u8>(), l22.len());
                }
                num_lists += 1;
                used += l22.len() as i64;
            }
        }
        if BUDGETED {
            work += len11 as i64;
        }
        if num_lists == 0 {
            continue;
        }

        let lists22 = &la_lists22_pair[..num_lists];
        for &r23 in list23 {
            let table33 = pt.table_for_p::<W, PREBUILT>(
                cand,
                usize::from(r23),
                &tables.rule_eval,
                &tables.row_order,
                build_scratch,
                memusage,
            );
            for &(l22_ptr, l22_len) in lists22 {
                // SAFETY: `l22_ptr..l22_ptr + l22_len` points into the immutable arena.
                let slice = unsafe { std::slice::from_raw_parts(l22_ptr.cast::<u16>(), l22_len) };
                for &r22 in slice {
                    // SAFETY: `table33` is valid and `r22 < (1 << w)`.
                    if unsafe { pt.has_row_w::<W>(table33, usize::from(r22)) } {
                        return 1;
                    }
                }
            }
            if BUDGETED {
                work += used;
                if work > budget {
                    return -1;
                }
            }
        }
    }
    0
}

#[inline(always)]
fn pairs_match_ov64(pairs: &[(u64, u64)], ml: [u64; 4], mh: [u64; 4]) -> bool {
    for &(bl, bh) in pairs {
        if ((bl & ml[0]) != 0 && (bh & mh[0]) != 0)
            || ((bl & ml[1]) != 0 && (bh & mh[1]) != 0)
            || ((bl & ml[2]) != 0 && (bh & mh[2]) != 0)
            || ((bl & ml[3]) != 0 && (bh & mh[3]) != 0)
        {
            return true;
        }
    }
    false
}

/// Unified factored-table cone lookahead (`W != 0` specialized, `W == 0` dynamic; `DEPTH in {1, 2, 3}`;
/// `BUDGETED` for hybrid). Computes `p22l`/`p22h`/`p23l`/`p23h` directly via hoisted shifts (no
/// `tables22_fac`/`tables23_fac`) and uses `init_i12` watermark (zero per-level `memset`).
#[allow(clippy::too_many_arguments)]
fn look_ahead_fast_factored_w<const W: usize, const DEPTH: u8, const BUDGETED: bool>(
    tables: &Tables,
    phases: &Phases,
    budget: i64,
    scratch: &mut WorkerScratch,
    path_rows: &[Row],
    cand_row: usize,
    row_phase: usize,
) -> i32 {
    let w = eff_w::<W>(tables.width);
    let fac: &FactoredTables = tables.factored_ref();
    let lb = if W != 0 {
        fac_low_half_bits(W)
    } else {
        fac.low_half_bits
    };
    let hb = if W != 0 {
        fac_high_half_bits(W)
    } else {
        fac.high_half_bits
    };
    let hs = if W != 0 {
        fac_high_half_shift(W)
    } else {
        fac.high_half_shift
    };
    let lr = if W != 0 {
        fac_low_result_bits(W)
    } else {
        fac.low_result_bits
    };
    let hr = if W != 0 {
        fac_high_result_bits(W)
    } else {
        fac.high_result_bits
    };
    let low_opp = if W != 0 {
        fac_low_offsets_per_pair(W)
    } else {
        fac.low_offsets_per_pair
    };
    let high_opp = if W != 0 {
        fac_high_offsets_per_pair(W)
    } else {
        fac.high_offsets_per_pair
    };
    let lm = (1usize << lb) - 1;
    let rm = (1usize << lr) - 1;

    scratch.ensure_la_level(cand_row);
    if !scratch.la_levels[cand_row].built0 {
        let p = phases.period;
        let f = phases.fwd_off[row_phase];
        let d = phases.double_off[row_phase];
        let t = phases.triple_off[row_phase];
        let row13_known = t >= p;
        let row_a1 = usize::from(path_rows[cand_row - p - f]);
        let row_a2 = usize::from(path_rows[cand_row - f]);
        let row_b1 = usize::from(path_rows[cand_row - p - d]);
        let row_b2 = usize::from(path_rows[cand_row - d]);
        let row_c2 = usize::from(path_rows[cand_row - t]);
        let row_c1 = if row13_known {
            usize::from(path_rows[cand_row + p - t])
        } else {
            usize::from(path_rows[cand_row - p - t])
        };
        let t11 = fac.table_ref_w::<W>(row_a1, row_a2);
        let lvl = &mut scratch.la_levels[cand_row];
        lvl.row13_known = row13_known;
        lvl.row_a2 = row_a2 as u16;
        lvl.row_b1 = row_b1 as u16;
        lvl.row_b2 = row_b2 as u16;
        lvl.row_c1 = row_c1 as u16;
        lvl.row_c2 = row_c2 as u16;
        lvl.table11_fac = t11;
        lvl.built0 = true;
    }

    let table11 = scratch.la_levels[cand_row].table11_fac;
    let cand = usize::from(path_rows[cand_row]);

    // O25/O30: For `6 <= w <= 12` (`lr <= 6 && hr <= 6`), keep `list11` in factored bitmask form
    // (`r11_l_bits[ov11]`, `r11_h_bits[ov11]`) and project `(i12, i13)` directly into a single
    // L1d-resident level-wide `valid11_fac` bitset (`32–512 B`, zero per-level `memset`).
    let use_factored_11 = (6..=12).contains(&w);
    let use_packed_u33 = use_factored_11 && DEPTH == 3 && lr <= 4 && hr <= 4;
    let mut ov11_mask = 0u8;
    let mut r11_l_bits = [0u64; 4];
    let mut r11_h_bits = [0u64; 4];
    let mut r11_l_rep = [0u64; 4];
    let mut r11_h_rep = [0u64; 4];
    let len11 = if use_factored_11 {
        let p11l = (table11 & 0xFFFF) as usize;
        let p11h = (table11 >> 16) as usize;
        let cand_l = cand & rm;
        let cand_h = cand >> lr;
        // SAFETY: `p11l`, `p11h`, `cand_l`, `cand_h` are bounded by the half-table sizes for `w`.
        unsafe {
            ov11_mask = *fac.low_half_masks.as_ptr().add((p11l << lr) | cand_l)
                & *fac.high_half_masks.as_ptr().add((p11h << hr) | cand_h);
            if ov11_mask == 0 {
                return 0;
            }
            let mut m = ov11_mask;
            if use_packed_u33 {
                while m != 0 {
                    let ov11 = m.trailing_zeros() as usize;
                    m &= m - 1;
                    let lb_bits = fac.low_r22_bits_w::<W>(p11l, cand_l, ov11);
                    let hb_bits = fac.high_r22_bits_w::<W>(p11h, cand_h, ov11);
                    *r11_l_bits.get_unchecked_mut(ov11) = lb_bits;
                    *r11_h_bits.get_unchecked_mut(ov11) = hb_bits;
                    *r11_l_rep.get_unchecked_mut(ov11) =
                        lb_bits.wrapping_mul(0x0001_0001_0001_0001u64);
                    *r11_h_rep.get_unchecked_mut(ov11) =
                        hb_bits.wrapping_mul(0x0001_0001_0001_0001u64);
                }
            } else {
                while m != 0 {
                    let ov11 = m.trailing_zeros() as usize;
                    m &= m - 1;
                    *r11_l_bits.get_unchecked_mut(ov11) =
                        fac.low_r22_bits_w::<W>(p11l, cand_l, ov11);
                    *r11_h_bits.get_unchecked_mut(ov11) =
                        fac.high_r22_bits_w::<W>(p11h, cand_h, ov11);
                }
            }
        }
        0usize
    } else {
        if scratch.la_decode11.len() < scratch.decode_cap {
            scratch.la_decode11.resize(scratch.decode_cap, 0);
        }
        let len = fac
            .rows_w::<W>(table11, cand, &mut scratch.la_decode11)
            .len();
        if len == 0 {
            return 0;
        }
        len
    };

    if !scratch.la_levels[cand_row].built1 {
        if use_factored_11 && DEPTH == 3 {
            let decode_cap = scratch.decode_cap;
            let lvl = &mut scratch.la_levels[cand_row];
            let tb = fac.table_ref_w::<W>(usize::from(lvl.row_b1), usize::from(lvl.row_b2));
            fac.decode_rows_into_w::<W>(tb, usize::from(lvl.row_a2), &mut lvl.list12, decode_cap);
            lvl.list13.clear();
            if !lvl.list12.is_empty() {
                if lvl.row13_known {
                    lvl.list13.push(lvl.row_c1);
                } else {
                    let tc = fac.table_ref_w::<W>(usize::from(lvl.row_c1), usize::from(lvl.row_c2));
                    fac.decode_rows_into_w::<W>(
                        tc,
                        usize::from(lvl.row_b2),
                        &mut lvl.list13,
                        decode_cap,
                    );
                }
            }
            if use_packed_u33 {
                let b2 = usize::from(lvl.row_b2);
                let b2_l = (b2 & lm) << lb;
                let b2_h = (b2 >> hs) << hb;
                let n = lvl.list12.len();
                lvl.list12_p22_pk.resize(n, [0u64; 2]);
                lvl.list12_p22_base.resize(n, 0);
                for i in 0..n {
                    // SAFETY: `i < n == lvl.list12.len()` and `p22l`/`p22h` are bounded by the
                    // half-table pair indices allocated for width `W`.
                    unsafe {
                        let row12 = usize::from(*lvl.list12.get_unchecked(i));
                        let p22l = b2_l | (row12 & lm);
                        let p22h = b2_h | (row12 >> hs);
                        *lvl.list12_p22_pk.get_unchecked_mut(i) = [
                            *fac.low_half_ov_masks16.as_ptr().add(p22l),
                            *fac.high_half_ov_masks16.as_ptr().add(p22h),
                        ];
                        *lvl.list12_p22_base.get_unchecked_mut(i) =
                            (p22l as u32) | ((p22h as u32) << 16);
                    }
                }
            }
        } else {
            if scratch.la_decode22.len() < scratch.decode_cap {
                scratch.la_decode22.resize(scratch.decode_cap, 0);
            }
            if scratch.la_decode23.len() < scratch.decode_cap {
                scratch.la_decode23.resize(scratch.decode_cap, 0);
            }
            let lvl = &mut scratch.la_levels[cand_row];
            let tb = fac.table_ref_w::<W>(usize::from(lvl.row_b1), usize::from(lvl.row_b2));
            let l12 = fac.rows_w::<W>(tb, usize::from(lvl.row_a2), &mut scratch.la_decode22);
            lvl.list12.clear();
            lvl.list12.extend_from_slice(l12);
            lvl.list13.clear();
            if DEPTH >= 2 && !lvl.list12.is_empty() {
                if lvl.row13_known {
                    lvl.list13.push(lvl.row_c1);
                } else {
                    let tc = fac.table_ref_w::<W>(usize::from(lvl.row_c1), usize::from(lvl.row_c2));
                    let l13 =
                        fac.rows_w::<W>(tc, usize::from(lvl.row_b2), &mut scratch.la_decode23);
                    lvl.list13.extend_from_slice(l13);
                }
            }
        }
        let lvl = &mut scratch.la_levels[cand_row];
        if DEPTH >= 2 && lvl.done_i13.len() < lvl.list12.len() {
            lvl.done_i13.resize(lvl.list12.len(), 0);
        }
        if use_factored_11 && DEPTH == 3 && !use_packed_u33 && lr <= 5 {
            let n12 = lvl.list12.len();
            let b2 = usize::from(lvl.row_b2);
            let b2_l_shift = (b2 & lm) << lb;
            let b2_h_shift = (b2 >> hs) << hb;
            let low_ov_ptr = fac.low_half_ov_masks.as_ptr();
            let high_ov_ptr = fac.high_half_ov_masks.as_ptr();
            lvl.p22_info.clear();
            lvl.p22_info.reserve(n12);
            for i in 0..n12 {
                let row12 = usize::from(lvl.list12[i]);
                let p22l = b2_l_shift | (row12 & lm);
                let p22h = b2_h_shift | (row12 >> hs);
                // SAFETY: `p22l`/`p22h` are bounded by the half-table pair counts for `W`.
                let l_ov = unsafe { *low_ov_ptr.add(p22l) };
                // SAFETY: `p22h` is bounded by the half-table pair count for `W`.
                let h_ov = unsafe { *high_ov_ptr.add(p22h) };
                let any_l = (l_ov[0] | l_ov[1] | l_ov[2] | l_ov[3]) as u32;
                let any_h = h_ov[0] | h_ov[1] | h_ov[2] | h_ov[3];
                lvl.p22_info.push(P22Info {
                    any_h,
                    any_l,
                    l_ov: [
                        l_ov[0] as u32,
                        l_ov[1] as u32,
                        l_ov[2] as u32,
                        l_ov[3] as u32,
                    ],
                    h_ov,
                    p22l: p22l as u16,
                    p22h: p22h as u16,
                });
            }
        }
        if use_factored_11 && DEPTH == 3 {
            let hr_len = 1usize << hr;
            let u33_words = if use_packed_u33 {
                4
            } else if lr <= 5 {
                hr_len / 2
            } else {
                hr_len
            };
            let use_rects = !use_packed_u33 && lr <= 5;
            if !use_rects {
                let need = lvl.list12.len() * u33_words;
                if lvl.u33_bits.len() < need {
                    lvl.u33_bits.resize(need, 0);
                }
            } else {
                lvl.u33_rects.clear();
                lvl.u33_rect_head.clear();
                lvl.u33_rect_head.resize(lvl.list12.len(), u32::MAX);
            }
            if use_packed_u33 {
                lvl.done_i13[..lvl.list12.len()].fill(0);
            } else {
                if lvl.u33_nonempty_h.len() < lvl.list12.len() {
                    lvl.u33_nonempty_h.resize(lvl.list12.len(), 0);
                }
                if lvl.u33_nonempty_l.len() < lvl.list12.len() {
                    lvl.u33_nonempty_l.resize(lvl.list12.len(), 0);
                }
            }
        }
        lvl.init_i12 = 0;
        lvl.last_hit_i12 = 0;
        lvl.built1 = true;
    }

    let lvl = &mut scratch.la_levels[cand_row];
    let list11 = &scratch.la_decode11[..len11];
    let list12 = lvl.list12.as_mut_slice();
    let list13 = lvl.list13.as_slice();
    let list12_p22_pk = lvl.list12_p22_pk.as_slice();
    let list12_p22_base = lvl.list12_p22_base.as_slice();
    let p22_info = lvl.p22_info.as_slice();
    if list12.is_empty() || (DEPTH >= 2 && list13.is_empty()) {
        return 0;
    }
    let row_b2 = usize::from(lvl.row_b2);
    let row_c2 = usize::from(lvl.row_c2);
    let b2_l_shift = (row_b2 & lm) << lb;
    let b2_h_shift = (row_b2 >> hs) << hb;
    let c2_l_shift = (row_c2 & lm) << lb;
    let c2_h_shift = (row_c2 >> hs) << hb;
    debug_assert!(w <= 14);

    // Packed `[u64; 4]` 16x16 `U33[i12]` + L1d-resident `ov_masks16` + branchless
    // `EXPAND8_U16_MASK` outer-product/intersection path (`6 <= w <= 8`, `DEPTH == 3`).
    if use_packed_u33 {
        let low_offs = fac.low_half_offsets.as_ptr();
        let high_offs = fac.high_half_offsets.as_ptr();
        let low_rows = fac.low_half_rows.as_ptr();
        let high_rows = fac.high_half_rows.as_ptr();
        let low_masks = fac.low_half_masks.as_ptr();
        let high_masks = fac.high_half_masks.as_ptr();
        let low_ov16 = fac.low_half_ov_masks16.as_ptr();
        let high_ov16 = fac.high_half_ov_masks16.as_ptr();
        let low_r22 = fac.low_half_r22_bits16.as_ptr();
        let high_r22 = fac.high_half_r22_bits16.as_ptr();
        let low_r22_shift = lr + 2;
        let high_r22_shift = hr + 2;
        let u33_base_ptr = lvl.u33_bits.as_mut_ptr();
        let done_i13 = lvl.done_i13.as_mut_slice();
        let last_hit_slot = &mut lvl.last_hit_i12;

        let any_rl_rep = r11_l_rep[0] | r11_l_rep[1] | r11_l_rep[2] | r11_l_rep[3];
        let any_rh_rep = r11_h_rep[0] | r11_h_rep[1] | r11_h_rep[2] | r11_h_rep[3];
        // SAFETY: All half-table, `ov_masks16`, `EXPAND8_U16_MASK`, and level-cache indices are
        // bounded by `FactoredTables` allocations for `lr <= 4 && hr <= 4` and `list12`/`list13`.
        unsafe {
            let mut r22_pairs = [(0u64, 0u64); 16];
            let mut work = 0i64;
            let l12_len = list12.len();
            let l13_len = list13.len();
            let mut i12 = usize::from(*last_hit_slot).min(l12_len - 1);
            let mut rem = l12_len;
            while rem != 0 {
                let raw12 = *list12.get_unchecked(i12);
                if (raw12 & 0x8000) == 0 {
                    let pk = *list12_p22_pk.get_unchecked(i12);
                    let p22l_pk = pk[0];
                    if (any_rl_rep & p22l_pk) != 0 {
                        let p22h_pk = pk[1];
                        if (any_rh_rep & p22h_pk) != 0 {
                            let base = *list12_p22_base.get_unchecked(i12);
                            let p22l = (base & 0xFFFF) as usize;
                            let p22h = (base >> 16) as usize;
                            let row12 = usize::from(raw12);
                            let done = usize::from(*done_i13.get_unchecked(i12));
                            let u33_u64 = u33_base_ptr.add(i12 * 4);
                            let (mut u0, mut u1, mut u2, mut u3) = (0u64, 0u64, 0u64, 0u64);

                            if done == l13_len {
                                u0 = *u33_u64;
                                u1 = *u33_u64.add(1);
                                u2 = *u33_u64.add(2);
                                u3 = *u33_u64.add(3);
                                let u_any = (u0 | u1) | (u2 | u3);
                                if u_any == 0 {
                                    *list12.get_unchecked_mut(i12) = raw12 | 0x8000;
                                } else {
                                    let mut m11 = ov11_mask;
                                    while m11 != 0 {
                                        let ov11 = m11.trailing_zeros() as usize;
                                        m11 &= m11 - 1;
                                        let hit_l4 = *r11_l_rep.get_unchecked(ov11) & p22l_pk;
                                        if hit_l4 == 0 {
                                            continue;
                                        }
                                        let hit_h4 = *r11_h_rep.get_unchecked(ov11) & p22h_pk;
                                        if hit_h4 == 0 {
                                            continue;
                                        }
                                        macro_rules! full_lane {
                                            ($v:expr, $shift:expr) => {{
                                                let mut hit_l = (hit_l4 >> $shift) & 0xFFFF;
                                                if hit_l != 0 {
                                                    let mut hit_h = (hit_h4 >> $shift) & 0xFFFF;
                                                    if hit_h != 0 {
                                                        let low_base =
                                                            (p22l << low_r22_shift) | $v;
                                                        let mut b_l = 0u64;
                                                        while hit_l != 0 {
                                                            let r11l =
                                                                hit_l.trailing_zeros() as usize;
                                                            hit_l &= hit_l - 1;
                                                            // SAFETY: `low_base | (r11l << 2)` is within `low_half_r22_bits16`.
                                                            b_l |= u64::from(
                                                                *low_r22
                                                                    .add(low_base | (r11l << 2)),
                                                            );
                                                        }
                                                        let bl_rep = b_l
                                                            .wrapping_mul(0x0001_0001_0001_0001u64);
                                                        if (u_any & bl_rep) != 0 {
                                                            let high_base = (p22h
                                                                << high_r22_shift)
                                                                | $v;
                                                            let mut b_h = 0u64;
                                                            while hit_h != 0 {
                                                                let r11h =
                                                                    hit_h.trailing_zeros() as usize;
                                                                hit_h &= hit_h - 1;
                                                                // SAFETY: `high_base | (r11h << 2)` is within `high_half_r22_bits16`.
                                                                b_h |= u64::from(
                                                                    *high_r22.add(
                                                                        high_base | (r11h << 2),
                                                                    ),
                                                                );
                                                            }
                                                            if intersects_outer_u16(
                                                                u0,
                                                                u1,
                                                                u2,
                                                                u3,
                                                                bl_rep,
                                                                b_h as u16,
                                                            ) {
                                                                *last_hit_slot = i12 as u16;
                                                                return 1;
                                                            }
                                                        }
                                                    }
                                                }
                                            }};
                                        }
                                        full_lane!(0usize, 0);
                                        full_lane!(1usize, 16);
                                        full_lane!(2usize, 32);
                                        full_lane!(3usize, 48);
                                    }
                                }
                            } else {
                                if done > 0 {
                                    u0 = *u33_u64;
                                    u1 = *u33_u64.add(1);
                                    u2 = *u33_u64.add(2);
                                    u3 = *u33_u64.add(3);
                                }
                                let u_any = (u0 | u1) | (u2 | u3);
                                let mut n_pairs = 0usize;
                                let mut m11 = ov11_mask;
                                while m11 != 0 {
                                    let ov11 = m11.trailing_zeros() as usize;
                                    m11 &= m11 - 1;
                                    let hit_l4 = *r11_l_rep.get_unchecked(ov11) & p22l_pk;
                                    if hit_l4 == 0 {
                                        continue;
                                    }
                                    let hit_h4 = *r11_h_rep.get_unchecked(ov11) & p22h_pk;
                                    if hit_h4 == 0 {
                                        continue;
                                    }
                                    macro_rules! partial_lane {
                                        ($v:expr, $shift:expr) => {{
                                            let mut hit_l = (hit_l4 >> $shift) & 0xFFFF;
                                            if hit_l != 0 {
                                                let mut hit_h = (hit_h4 >> $shift) & 0xFFFF;
                                                if hit_h != 0 {
                                                    let low_base = (p22l << low_r22_shift) | $v;
                                                    let mut b_l = 0u64;
                                                    while hit_l != 0 {
                                                        let r11l =
                                                            hit_l.trailing_zeros() as usize;
                                                        hit_l &= hit_l - 1;
                                                        // SAFETY: `low_base | (r11l << 2)` is within `low_half_r22_bits16`.
                                                        b_l |= u64::from(
                                                            *low_r22.add(low_base | (r11l << 2)),
                                                        );
                                                    }
                                                    let high_base =
                                                        (p22h << high_r22_shift) | $v;
                                                    let mut b_h = 0u64;
                                                    while hit_h != 0 {
                                                        let r11h =
                                                            hit_h.trailing_zeros() as usize;
                                                        hit_h &= hit_h - 1;
                                                        // SAFETY: `high_base | (r11h << 2)` is within `high_half_r22_bits16`.
                                                        b_h |= u64::from(
                                                            *high_r22
                                                                .add(high_base | (r11h << 2)),
                                                        );
                                                    }
                                                    let bl_rep = b_l
                                                        .wrapping_mul(0x0001_0001_0001_0001u64);
                                                    if (u_any & bl_rep) != 0
                                                        && intersects_outer_u16(
                                                            u0,
                                                            u1,
                                                            u2,
                                                            u3,
                                                            bl_rep,
                                                            b_h as u16,
                                                        )
                                                    {
                                                        *last_hit_slot = i12 as u16;
                                                        return 1;
                                                    }
                                                    *r22_pairs.get_unchecked_mut(n_pairs) =
                                                        (bl_rep, b_h);
                                                    n_pairs += 1;
                                                }
                                            }
                                        }};
                                    }
                                    partial_lane!(0usize, 0);
                                    partial_lane!(1usize, 16);
                                    partial_lane!(2usize, 32);
                                    partial_lane!(3usize, 48);
                                }
                                if n_pairs != 0 {
                                    let pairs_slice = r22_pairs.get_unchecked(..n_pairs);
                                    let r12l = row12 & rm;
                                    let r12h = row12 >> lr;
                                    for i13 in done..l13_len {
                                        let row13 = usize::from(*list13.get_unchecked(i13));
                                        let p23l = c2_l_shift | (row13 & lm);
                                        let p23h = c2_h_shift | (row13 >> hs);
                                        let mut m23 = *low_masks.add((p23l << lr) | r12l)
                                            & *high_masks.add((p23h << hr) | r12h);
                                        if m23 == 0 {
                                            continue;
                                        }
                                        let o23l = low_offs.add(p23l * low_opp + (r12l << 2));
                                        let o23h = high_offs.add(p23h * high_opp + (r12h << 2));
                                        let e23l = low_rows.add(p23l << lb);
                                        let e23h = high_rows.add(p23h << hb);
                                        let l13_shift = (row13 & lm) << lb;
                                        let h13_shift = (row13 >> hs) << hb;
                                        let mut e0 = 0u64;
                                        let mut e1 = 0u64;
                                        let mut e2 = 0u64;
                                        let mut e3 = 0u64;
                                        while m23 != 0 {
                                            let u = m23.trailing_zeros() as usize;
                                            m23 &= m23 - 1;
                                            let s23l_u8 = *o23l.add(u);
                                            let t23l_u8 = *o23l.add(u + 1);
                                            let s23l = usize::from(s23l_u8);
                                            let len_l = fac_wrap_len(s23l_u8, t23l_u8);
                                            let mut ml_pk = *low_ov16
                                                .add(l13_shift | usize::from(*e23l.add(s23l)));
                                            for i23 in (s23l + 1)..(s23l + len_l) {
                                                ml_pk |= *low_ov16
                                                    .add(l13_shift | usize::from(*e23l.add(i23)));
                                            }
                                            let s23h_u8 = *o23h.add(u);
                                            let t23h_u8 = *o23h.add(u + 1);
                                            let s23h = usize::from(s23h_u8);
                                            let len_h = fac_wrap_len(s23h_u8, t23h_u8);
                                            let mut mh_pk = *high_ov16
                                                .add(h13_shift | usize::from(*e23h.add(s23h)));
                                            for i23 in (s23h + 1)..(s23h + len_h) {
                                                mh_pk |= *high_ov16
                                                    .add(h13_shift | usize::from(*e23h.add(i23)));
                                            }
                                            let o = expand_outer_u16(ml_pk, mh_pk);
                                            e0 |= o[0];
                                            e1 |= o[1];
                                            e2 |= o[2];
                                            e3 |= o[3];
                                            if BUDGETED {
                                                work += (len_l + len_h) as i64;
                                            }
                                        }
                                        let ext0 = e0;
                                        let ext1 = e1;
                                        let ext2 = e2;
                                        let ext3 = e3;

                                        let ext_any = (ext0 | ext1) | (ext2 | ext3);
                                        if ext_any != 0 {
                                            u0 |= ext0;
                                            u1 |= ext1;
                                            u2 |= ext2;
                                            u3 |= ext3;
                                            for &(bl_rep, bh) in pairs_slice {
                                                if (ext_any & bl_rep) != 0
                                                    && intersects_outer_u16(
                                                        ext0, ext1, ext2, ext3, bl_rep, bh as u16,
                                                    )
                                                {
                                                    *u33_u64 = u0;
                                                    *u33_u64.add(1) = u1;
                                                    *u33_u64.add(2) = u2;
                                                    *u33_u64.add(3) = u3;
                                                    *done_i13.get_unchecked_mut(i12) =
                                                        (i13 + 1) as u16;
                                                    *last_hit_slot = i12 as u16;
                                                    return 1;
                                                }
                                            }
                                        }
                                        if BUDGETED && work > budget {
                                            *u33_u64 = u0;
                                            *u33_u64.add(1) = u1;
                                            *u33_u64.add(2) = u2;
                                            *u33_u64.add(3) = u3;
                                            *done_i13.get_unchecked_mut(i12) = (i13 + 1) as u16;
                                            return -1;
                                        }
                                    }
                                    *u33_u64 = u0;
                                    *u33_u64.add(1) = u1;
                                    *u33_u64.add(2) = u2;
                                    *u33_u64.add(3) = u3;
                                    *done_i13.get_unchecked_mut(i12) = l13_len as u16;
                                    if ((u0 | u1) | (u2 | u3)) == 0 {
                                        *list12.get_unchecked_mut(i12) = raw12 | 0x8000;
                                    }
                                }
                            }
                        }
                    }
                }
                rem -= 1;
                i12 += 1;
                if i12 == l12_len {
                    i12 = 0;
                }
            }
        }
        return 0;
    }

    // O25/O30: Fast factored `list11` + per-`i12` `U33[i12]` bitmatrix (`9 <= w <= 12` or
    // `DEPTH < 3`, `lr <= 6 && hr <= 6`) with stack `[(u64, u64); 16]` `r22_pairs` and
    // `p22l_any`/`p22h_any` filters.
    if use_factored_11 {
        let hr_len = 1usize << hr;
        let u33_words = if lr <= 5 { hr_len / 2 } else { hr_len };
        let low_offs = fac.low_half_offsets.as_ptr();
        let high_offs = fac.high_half_offsets.as_ptr();
        let low_rows = fac.low_half_rows.as_ptr();
        let high_rows = fac.high_half_rows.as_ptr();
        let low_masks = fac.low_half_masks.as_ptr();
        let high_masks = fac.high_half_masks.as_ptr();
        let low_ov = fac.low_half_ov_masks.as_ptr();
        let high_ov = fac.high_half_ov_masks.as_ptr();
        let u33_base_ptr = lvl.u33_bits.as_mut_ptr();
        let u33_rects = &mut lvl.u33_rects;
        let u33_rect_head = lvl.u33_rect_head.as_mut_slice();
        let u33_nonempty_h = lvl.u33_nonempty_h.as_mut_slice();
        let u33_nonempty_l = lvl.u33_nonempty_l.as_mut_slice();
        let done_i13 = lvl.done_i13.as_mut_slice();
        let last_hit_slot = &mut lvl.last_hit_i12;
        let init_i12_slot = &mut lvl.init_i12;

        let any_rl = r11_l_bits[0] | r11_l_bits[1] | r11_l_bits[2] | r11_l_bits[3];
        let any_rh = r11_h_bits[0] | r11_h_bits[1] | r11_h_bits[2] | r11_h_bits[3];

        // SAFETY: All half-table and level-cache indices are bounded by `FactoredTables`
        // allocations for `w` (`lr <= 6 && hr <= 6`), `list12.len()` / `list13.len()`, and the
        // per-level `u33_rect_head` / `u33_rects` indices built in this call sequence.
        unsafe {
            let mut r22_pairs = [(0u64, 0u64); 16];
            let mut work = 0i64;
            let start_hint = usize::from(*last_hit_slot).min(list12.len() - 1);
            for step in 0..list12.len() {
                let i12 = if step == 0 {
                    start_hint
                } else if step <= start_hint {
                    step - 1
                } else {
                    step
                };
                debug_assert!(i12 <= usize::from(*init_i12_slot));
                let is_new_i12 = i12 == usize::from(*init_i12_slot);
                if is_new_i12 {
                    *init_i12_slot = (i12 + 1) as u16;
                    if DEPTH >= 2 {
                        *done_i13.get_unchecked_mut(i12) = 0;
                    }
                    if DEPTH == 3 {
                        *u33_nonempty_h.get_unchecked_mut(i12) = 0;
                        *u33_nonempty_l.get_unchecked_mut(i12) = 0;
                        if lr <= 5 {
                            *u33_rect_head.get_unchecked_mut(i12) = u32::MAX;
                        }
                    }
                }
                let raw12 = *list12.get_unchecked(i12);
                if (raw12 & 0x8000) != 0 {
                    continue;
                }
                let row12 = usize::from(raw12);
                let (p22l, p22h, p22l_ov, p22h_ov) = if DEPTH == 3 && lr <= 5 {
                    let info = p22_info.get_unchecked(i12);
                    if (any_rl & u64::from(info.any_l)) == 0 {
                        continue;
                    }
                    if (any_rh & info.any_h) == 0 {
                        continue;
                    }
                    (
                        usize::from(info.p22l),
                        usize::from(info.p22h),
                        [
                            u64::from(info.l_ov[0]),
                            u64::from(info.l_ov[1]),
                            u64::from(info.l_ov[2]),
                            u64::from(info.l_ov[3]),
                        ],
                        info.h_ov,
                    )
                } else {
                    let p22l = b2_l_shift | (row12 & lm);
                    let p22l_ov = *low_ov.add(p22l);
                    let p22l_any = p22l_ov[0] | p22l_ov[1] | p22l_ov[2] | p22l_ov[3];
                    if (any_rl & p22l_any) == 0 {
                        continue;
                    }
                    let p22h = b2_h_shift | (row12 >> hs);
                    let p22h_ov = *high_ov.add(p22h);
                    let p22h_any = p22h_ov[0] | p22h_ov[1] | p22h_ov[2] | p22h_ov[3];
                    if (any_rh & p22h_any) == 0 {
                        continue;
                    }
                    (p22l, p22h, p22l_ov, p22h_ov)
                };

                if DEPTH == 1 || DEPTH == 2 {
                    let mut can_reach = false;
                    let mut m11 = ov11_mask;
                    'reach: while m11 != 0 {
                        let ov11 = m11.trailing_zeros() as usize;
                        m11 &= m11 - 1;
                        let rl_m = *r11_l_bits.get_unchecked(ov11);
                        let rh_m = *r11_h_bits.get_unchecked(ov11);
                        for v in 0..4usize {
                            if (rl_m & *p22l_ov.get_unchecked(v)) != 0
                                && (rh_m & *p22h_ov.get_unchecked(v)) != 0
                            {
                                can_reach = true;
                                break 'reach;
                            }
                        }
                    }
                    if !can_reach {
                        continue;
                    }
                    if DEPTH == 1 {
                        *last_hit_slot = i12 as u16;
                        return 1;
                    }
                    if *done_i13.get_unchecked(i12) != 0 {
                        *last_hit_slot = i12 as u16;
                        return 1;
                    }
                    let r12l = row12 & rm;
                    let r12h = row12 >> lr;
                    let mut found23 = false;
                    for &r13_u16 in list13 {
                        let row13 = usize::from(r13_u16);
                        let p23l = c2_l_shift | (row13 & lm);
                        let p23h = c2_h_shift | (row13 >> hs);
                        if (*low_masks.add((p23l << lr) | r12l)
                            & *high_masks.add((p23h << hr) | r12h))
                            != 0
                        {
                            found23 = true;
                            break;
                        }
                    }
                    if found23 {
                        *done_i13.get_unchecked_mut(i12) = 1;
                        *last_hit_slot = i12 as u16;
                        return 1;
                    }
                    *list12.get_unchecked_mut(i12) = raw12 | 0x8000;
                    continue;
                }

                // `DEPTH == 3`: fast `U33[i12]` query / incremental fill (`9 <= w <= 12`).
                let done = if is_new_i12 {
                    0usize
                } else {
                    usize::from(*done_i13.get_unchecked(i12))
                };
                let u33_u64 = if lr <= 5 {
                    ptr::null_mut()
                } else {
                    u33_base_ptr.add(i12 * u33_words)
                };
                let mut nonempty_h = if is_new_i12 {
                    0u64
                } else {
                    *u33_nonempty_h.get_unchecked(i12)
                };
                let mut nonempty_l = if is_new_i12 {
                    0u64
                } else {
                    *u33_nonempty_l.get_unchecked(i12)
                };
                if done == list13.len() {
                    if nonempty_h == 0 {
                        *list12.get_unchecked_mut(i12) = raw12 | 0x8000;
                        continue;
                    }
                    let mut m11 = ov11_mask;
                    while m11 != 0 {
                        let ov11 = m11.trailing_zeros() as usize;
                        m11 &= m11 - 1;
                        let rl_mask = *r11_l_bits.get_unchecked(ov11);
                        let rh_mask = *r11_h_bits.get_unchecked(ov11);
                        for v in 0..4usize {
                            let mut hit_l = rl_mask & *p22l_ov.get_unchecked(v);
                            if hit_l == 0 {
                                continue;
                            }
                            let mut hit_h = rh_mask & *p22h_ov.get_unchecked(v);
                            if hit_h == 0 {
                                continue;
                            }
                            let mut b_l = 0u64;
                            while hit_l != 0 {
                                let r11l = hit_l.trailing_zeros() as usize;
                                hit_l &= hit_l - 1;
                                b_l |= fac.low_r22_bits_w::<W>(p22l, r11l, v);
                            }
                            if (b_l & nonempty_l) == 0 {
                                continue;
                            }
                            let mut b_h = 0u64;
                            while hit_h != 0 {
                                let r11h = hit_h.trailing_zeros() as usize;
                                hit_h &= hit_h - 1;
                                b_h |= fac.high_r22_bits_w::<W>(p22h, r11h, v);
                            }
                            if (b_h & nonempty_h) == 0 {
                                continue;
                            }
                            if lr <= 5 {
                                let mut ri = *u33_rect_head.get_unchecked(i12);
                                while ri != u32::MAX {
                                    let rect = *u33_rects.get_unchecked(ri as usize);
                                    if (b_h & rect.mh) != 0 && (b_l & u64::from(rect.ml)) != 0 {
                                        *last_hit_slot = i12 as u16;
                                        return 1;
                                    }
                                    ri = rect.next;
                                }
                            } else {
                                let mut mh = b_h & nonempty_h;
                                while mh != 0 {
                                    let r22h = mh.trailing_zeros() as usize;
                                    mh &= mh - 1;
                                    let row_bits = *u33_u64.add(r22h);
                                    if (row_bits & b_l) != 0 {
                                        *last_hit_slot = i12 as u16;
                                        return 1;
                                    }
                                }
                            }
                        }
                    }
                    continue;
                }

                // Partial or unstarted `U33[i12]`: build at most 16 stack `(b_l, b_h)` pairs
                // while testing already-cached `U33[i12]` on the fly.
                let mut n_pairs = 0usize;
                let mut m11 = ov11_mask;
                while m11 != 0 {
                    let ov11 = m11.trailing_zeros() as usize;
                    m11 &= m11 - 1;
                    let rl_mask = *r11_l_bits.get_unchecked(ov11);
                    let rh_mask = *r11_h_bits.get_unchecked(ov11);
                    for v in 0..4usize {
                        let mut hit_l = rl_mask & *p22l_ov.get_unchecked(v);
                        if hit_l == 0 {
                            continue;
                        }
                        let mut hit_h = rh_mask & *p22h_ov.get_unchecked(v);
                        if hit_h == 0 {
                            continue;
                        }
                        let mut b_l = 0u64;
                        while hit_l != 0 {
                            let r11l = hit_l.trailing_zeros() as usize;
                            hit_l &= hit_l - 1;
                            b_l |= fac.low_r22_bits_w::<W>(p22l, r11l, v);
                        }
                        let mut b_h = 0u64;
                        while hit_h != 0 {
                            let r11h = hit_h.trailing_zeros() as usize;
                            hit_h &= hit_h - 1;
                            b_h |= fac.high_r22_bits_w::<W>(p22h, r11h, v);
                        }
                        if done > 0 && (b_l & nonempty_l) != 0 && (b_h & nonempty_h) != 0 {
                            if lr <= 5 {
                                let mut ri = *u33_rect_head.get_unchecked(i12);
                                while ri != u32::MAX {
                                    let rect = *u33_rects.get_unchecked(ri as usize);
                                    if (b_h & rect.mh) != 0 && (b_l & u64::from(rect.ml)) != 0 {
                                        *last_hit_slot = i12 as u16;
                                        return 1;
                                    }
                                    ri = rect.next;
                                }
                            } else {
                                let mut mh = b_h & nonempty_h;
                                while mh != 0 {
                                    let r22h = mh.trailing_zeros() as usize;
                                    mh &= mh - 1;
                                    let row_bits = *u33_u64.add(r22h);
                                    if (row_bits & b_l) != 0 {
                                        *last_hit_slot = i12 as u16;
                                        return 1;
                                    }
                                }
                            }
                        }
                        *r22_pairs.get_unchecked_mut(n_pairs) = (b_l, b_h);
                        n_pairs += 1;
                    }
                }
                if n_pairs == 0 {
                    continue;
                }
                let pairs_slice = r22_pairs.get_unchecked(..n_pairs);

                if lr > 5 && done == 0 {
                    std::ptr::write_bytes(u33_u64, 0, u33_words);
                }

                let r12l = row12 & rm;
                let r12h = row12 >> lr;
                for i13 in done..list13.len() {
                    let row13 = usize::from(*list13.get_unchecked(i13));
                    let p23l = c2_l_shift | (row13 & lm);
                    let p23h = c2_h_shift | (row13 >> hs);
                    let mut m23 =
                        *low_masks.add((p23l << lr) | r12l) & *high_masks.add((p23h << hr) | r12h);
                    if m23 == 0 {
                        *done_i13.get_unchecked_mut(i12) = (i13 + 1) as u16;
                        continue;
                    }
                    let mut matched = false;
                    let o23l = low_offs.add(p23l * low_opp + (r12l << 2));
                    let o23h = high_offs.add(p23h * high_opp + (r12h << 2));
                    let e23l = low_rows.add(p23l << lb);
                    let e23h = high_rows.add(p23h << hb);
                    let l13_shift = (row13 & lm) << lb;
                    let h13_shift = (row13 >> hs) << hb;

                    while m23 != 0 {
                        let u = m23.trailing_zeros() as usize;
                        m23 &= m23 - 1;
                        let s23l_u8 = *o23l.add(u);
                        let t23l_u8 = *o23l.add(u + 1);
                        let s23l = usize::from(s23l_u8);
                        let len_l = fac_wrap_len(s23l_u8, t23l_u8);
                        let mut ml = *low_ov.add(l13_shift | usize::from(*e23l.add(s23l)));
                        for i23 in (s23l + 1)..(s23l + len_l) {
                            let m = *low_ov.add(l13_shift | usize::from(*e23l.add(i23)));
                            ml[0] |= m[0];
                            ml[1] |= m[1];
                            ml[2] |= m[2];
                            ml[3] |= m[3];
                        }

                        let s23h_u8 = *o23h.add(u);
                        let t23h_u8 = *o23h.add(u + 1);
                        let s23h = usize::from(s23h_u8);
                        let len_h = fac_wrap_len(s23h_u8, t23h_u8);
                        let mut mh_ov = *high_ov.add(h13_shift | usize::from(*e23h.add(s23h)));
                        for i23 in (s23h + 1)..(s23h + len_h) {
                            let m = *high_ov.add(h13_shift | usize::from(*e23h.add(i23)));
                            mh_ov[0] |= m[0];
                            mh_ov[1] |= m[1];
                            mh_ov[2] |= m[2];
                            mh_ov[3] |= m[3];
                        }

                        for ov33 in 0..4usize {
                            let ml_w = *ml.get_unchecked(ov33);
                            if ml_w != 0 {
                                let mut m = *mh_ov.get_unchecked(ov33);
                                if m != 0 {
                                    nonempty_h |= m;
                                    nonempty_l |= ml_w;
                                    if lr <= 5 {
                                        let head = u33_rect_head.get_unchecked_mut(i12);
                                        let idx = u33_rects.len() as u32;
                                        u33_rects.push(U33Rect {
                                            mh: m,
                                            ml: ml_w as u32,
                                            next: *head,
                                        });
                                        *head = idx;
                                    } else {
                                        while m != 0 {
                                            let r22h = m.trailing_zeros() as usize;
                                            m &= m - 1;
                                            *u33_u64.add(r22h) |= ml_w;
                                        }
                                    }
                                }
                            }
                        }

                        if !matched && pairs_match_ov64(pairs_slice, ml, mh_ov) {
                            matched = true;
                        }
                        if BUDGETED {
                            work += (len_l + len_h) as i64;
                        }
                    }

                    // Watermark invariant: all `u` of `i13` are merged into `U33[i12]`.
                    *done_i13.get_unchecked_mut(i12) = (i13 + 1) as u16;
                    *u33_nonempty_h.get_unchecked_mut(i12) = nonempty_h;
                    *u33_nonempty_l.get_unchecked_mut(i12) = nonempty_l;
                    if matched {
                        *last_hit_slot = i12 as u16;
                        return 1;
                    }
                    if BUDGETED && work > budget {
                        return -1;
                    }
                }
                if nonempty_h == 0 {
                    *list12.get_unchecked_mut(i12) = raw12 | 0x8000;
                }
            }
        }
        return 0;
    }

    // `w < 6 || w > 12` factored fallback (`-DINNER_SPLIT` hoisted descriptor).
    let keep11 = scratch.la_decode22.as_mut_slice();
    let keep11_m22 = scratch.la_decode23.as_mut_slice();
    let done_i13 = lvl.done_i13.as_mut_slice();
    let init_i12_slot = &mut lvl.init_i12;
    let last_hit_slot = &mut lvl.last_hit_i12;
    debug_assert!(list11.len() <= keep11.len());
    debug_assert!(list11.len() <= keep11_m22.len());

    let mut desc23 = super::tables::FactoredInner23::new_empty();
    let mut work = 0i64;
    let start_hint = usize::from(*last_hit_slot).min(list12.len() - 1);
    for step in 0..list12.len() {
        let i12 = if step == 0 {
            start_hint
        } else if step <= start_hint {
            step - 1
        } else {
            step
        };
        debug_assert!(i12 <= usize::from(*init_i12_slot));
        if i12 == usize::from(*init_i12_slot) {
            *init_i12_slot = (i12 + 1) as u16;
            if DEPTH >= 2 {
                // SAFETY: `i12 < list12.len() <= done_i13.len()`.
                unsafe {
                    *done_i13.get_unchecked_mut(i12) = 0;
                }
            }
        }
        // SAFETY: `i12 < list12.len()`.
        let raw12 = unsafe { *list12.get_unchecked(i12) };
        if (raw12 & 0x8000) != 0 {
            continue;
        }
        let row12 = usize::from(raw12);
        let table22 =
            ((b2_l_shift | (row12 & lm)) as u32) | (((b2_h_shift | (row12 >> hs)) as u32) << 16);
        let mut nk = 0usize;
        for &r11 in list11 {
            let m22 = fac.m22_w::<W>(table22, usize::from(r11));
            if m22 != 0 {
                if DEPTH == 1 {
                    *last_hit_slot = i12 as u16;
                    return 1;
                }
                // SAFETY: `nk < list11.len() <= keep11.len() == keep11_m22.len()`.
                unsafe {
                    *keep11.get_unchecked_mut(nk) = r11;
                    *keep11_m22.get_unchecked_mut(nk) = u16::from(m22);
                }
                nk += 1;
                if DEPTH == 2 {
                    break;
                }
            }
        }
        if BUDGETED {
            work += list11.len() as i64;
        }
        if nk == 0 {
            continue;
        }
        if DEPTH == 2 {
            // SAFETY: `i12 < list12.len() <= done_i13.len()`.
            if unsafe { *done_i13.get_unchecked(i12) } != 0 {
                *last_hit_slot = i12 as u16;
                return 1;
            }
            let mut found23 = false;
            for &r13_u16 in list13 {
                let row13 = usize::from(r13_u16);
                let table23 = ((c2_l_shift | (row13 & lm)) as u32)
                    | (((c2_h_shift | (row13 >> hs)) as u32) << 16);
                if fac.m22_w::<W>(table23, row12) != 0 {
                    found23 = true;
                    break;
                }
            }
            if found23 {
                // SAFETY: `i12 < list12.len() <= done_i13.len()`.
                unsafe {
                    *done_i13.get_unchecked_mut(i12) = 1;
                }
                *last_hit_slot = i12 as u16;
                return 1;
            }
            // SAFETY: `i12 < list12.len()`.
            unsafe {
                *list12.get_unchecked_mut(i12) = raw12 | 0x8000;
            }
            continue;
        }

        let mut any_i13 = false;
        for &r13_u16 in list13 {
            let row13 = usize::from(r13_u16);
            let table23 = ((c2_l_shift | (row13 & lm)) as u32)
                | (((c2_h_shift | (row13 >> hs)) as u32) << 16);
            if !fac.prepare_inner_23_into_w::<W>(table23, row12, row13, &mut desc23) {
                continue;
            }
            any_i13 = true;
            for k in 0..nk {
                // SAFETY: `k < nk <= keep11.len() == keep11_m22.len()`.
                let (r11, m22) = unsafe {
                    (
                        usize::from(*keep11.get_unchecked(k)),
                        *keep11_m22.get_unchecked(k) as u8,
                    )
                };
                if fac.factored_inner_with_23_m22_w::<W>(table22, r11, m22, &mut desc23) {
                    *last_hit_slot = i12 as u16;
                    return 1;
                }
            }
            if BUDGETED {
                work += nk as i64;
                if work > budget {
                    return -1;
                }
            }
        }
        if !any_i13 {
            // SAFETY: `i12 < list12.len()`; bit 15 marks dead `i12` (`w <= 14` => `row12 < 16384`).
            unsafe {
                *list12.get_unchecked_mut(i12) = raw12 | 0x8000;
            }
        }
    }
    0
}

/// Unified `triple_off == period` (`c/3`) factored-table lookahead (`W != 0` specialized, `W == 0`
/// dynamic; `DEPTH in {1, 2, 3}`; `BUDGETED` for hybrid). Uses factored bitmask `list11` for
/// `6 <= w <= 12` (O33a) and hoisted shift table refs.
#[allow(clippy::too_many_arguments)]
fn look_ahead_c3_factored_w<const W: usize, const DEPTH: u8, const BUDGETED: bool>(
    tables: &Tables,
    phases: &Phases,
    budget: i64,
    scratch: &mut WorkerScratch,
    path_rows: &[Row],
    cand_row: usize,
    row_phase: usize,
) -> i32 {
    let w = eff_w::<W>(tables.width);
    let fac: &FactoredTables = tables.factored_ref();
    let lb = if W != 0 {
        fac_low_half_bits(W)
    } else {
        fac.low_half_bits
    };
    let hb = if W != 0 {
        fac_high_half_bits(W)
    } else {
        fac.high_half_bits
    };
    let hs = if W != 0 {
        fac_high_half_shift(W)
    } else {
        fac.high_half_shift
    };
    let lr = if W != 0 {
        fac_low_result_bits(W)
    } else {
        fac.low_result_bits
    };
    let hr = if W != 0 {
        fac_high_result_bits(W)
    } else {
        fac.high_result_bits
    };
    let low_opp = if W != 0 {
        fac_low_offsets_per_pair(W)
    } else {
        fac.low_offsets_per_pair
    };
    let high_opp = if W != 0 {
        fac_high_offsets_per_pair(W)
    } else {
        fac.high_offsets_per_pair
    };
    let lm = (1usize << lb) - 1;
    let rm = (1usize << lr) - 1;

    scratch.ensure_la_level(cand_row);
    if !scratch.la_levels[cand_row].built0 {
        let p = phases.period;
        let f = phases.fwd_off[row_phase];
        let d = phases.double_off[row_phase];
        let t = phases.triple_off[row_phase];
        let row_a1 = usize::from(path_rows[cand_row - p - f]);
        let row_a2 = usize::from(path_rows[cand_row - f]);
        let row_b1 = usize::from(path_rows[cand_row - p - d]);
        let row_b2 = usize::from(path_rows[cand_row - d]);
        let row_c2 = usize::from(path_rows[cand_row - t]);
        let t11 = fac.table_ref_w::<W>(row_a1, row_a2);
        let lvl = &mut scratch.la_levels[cand_row];
        lvl.row13_known = true;
        lvl.row_a2 = row_a2 as u16;
        lvl.row_b1 = row_b1 as u16;
        lvl.row_b2 = row_b2 as u16;
        lvl.row_c2 = row_c2 as u16;
        lvl.table11_fac = t11;
        lvl.built0 = true;
    }

    let table11 = scratch.la_levels[cand_row].table11_fac;
    let cand = usize::from(path_rows[cand_row]);
    let use_factored_11 = (6..=12).contains(&w);
    let mut ov11_mask = 0u8;
    let mut r11_l_bits = [0u64; 4];
    let mut r11_h_bits = [0u64; 4];
    let len11 = if use_factored_11 {
        let p11l = (table11 & 0xFFFF) as usize;
        let p11h = (table11 >> 16) as usize;
        let cand_l = cand & rm;
        let cand_h = cand >> lr;
        // SAFETY: `p11l`, `p11h`, `cand_l`, `cand_h` are bounded by `FactoredTables` sizes for `w`.
        unsafe {
            ov11_mask = *fac.low_half_masks.as_ptr().add((p11l << lr) | cand_l)
                & *fac.high_half_masks.as_ptr().add((p11h << hr) | cand_h);
            if ov11_mask == 0 {
                return 0;
            }
            let mut m = ov11_mask;
            while m != 0 {
                let ov11 = m.trailing_zeros() as usize;
                m &= m - 1;
                *r11_l_bits.get_unchecked_mut(ov11) = fac.low_r22_bits_w::<W>(p11l, cand_l, ov11);
                *r11_h_bits.get_unchecked_mut(ov11) = fac.high_r22_bits_w::<W>(p11h, cand_h, ov11);
            }
        }
        0usize
    } else {
        if scratch.la_decode11.len() < scratch.decode_cap {
            scratch.la_decode11.resize(scratch.decode_cap, 0);
        }
        let len = fac
            .rows_w::<W>(table11, cand, &mut scratch.la_decode11)
            .len();
        if len == 0 {
            return 0;
        }
        len
    };

    if !scratch.la_levels[cand_row].built1 {
        if scratch.la_decode22.len() < scratch.decode_cap {
            scratch.la_decode22.resize(scratch.decode_cap, 0);
        }
        let lvl = &mut scratch.la_levels[cand_row];
        let tb = fac.table_ref_w::<W>(usize::from(lvl.row_b1), usize::from(lvl.row_b2));
        let l12 = fac.rows_w::<W>(tb, usize::from(lvl.row_a2), &mut scratch.la_decode22);
        lvl.list12.clear();
        lvl.list12.extend_from_slice(l12);
        lvl.last_hit_i12 = 0;
        lvl.built1 = true;
    }

    let lvl = &mut scratch.la_levels[cand_row];
    let list12 = lvl.list12.as_slice();
    if list12.is_empty() {
        return 0;
    }
    let row_b2 = usize::from(lvl.row_b2);
    let row_c2 = usize::from(lvl.row_c2);
    let b2_l_shift = (row_b2 & lm) << lb;
    let b2_h_shift = (row_b2 >> hs) << hb;
    let last_hit_slot = &mut lvl.last_hit_i12;

    if use_factored_11 {
        let low_offs = fac.low_half_offsets.as_ptr();
        let high_offs = fac.high_half_offsets.as_ptr();
        let low_rows = fac.low_half_rows.as_ptr();
        let high_rows = fac.high_half_rows.as_ptr();
        let low_masks = fac.low_half_masks.as_ptr();
        let high_masks = fac.high_half_masks.as_ptr();
        let low_ov = fac.low_half_ov_masks.as_ptr();
        let high_ov = fac.high_half_ov_masks.as_ptr();
        let any_rl = r11_l_bits[0] | r11_l_bits[1] | r11_l_bits[2] | r11_l_bits[3];
        let any_rh = r11_h_bits[0] | r11_h_bits[1] | r11_h_bits[2] | r11_h_bits[3];
        let p23l = ((row_c2 & lm) << lb) | (cand & lm);
        let p23h = ((row_c2 >> hs) << hb) | (cand >> hs);
        let l13_shift = (cand & lm) << lb;
        let h13_shift = (cand >> hs) << hb;

        // SAFETY: All half-table indices are bounded by `FactoredTables` allocations for `w`.
        unsafe {
            let e23l = low_rows.add(p23l << lb);
            let e23h = high_rows.add(p23h << hb);
            let mut r22_pairs = [(0u64, 0u64); 16];
            let mut work = 0i64;
            let start_hint = usize::from(*last_hit_slot).min(list12.len() - 1);
            for step in 0..list12.len() {
                let i12 = if step == 0 {
                    start_hint
                } else if step <= start_hint {
                    step - 1
                } else {
                    step
                };
                let row12 = usize::from(*list12.get_unchecked(i12));
                let r12l = row12 & rm;
                let r12h = row12 >> lr;
                let mut m23 = if DEPTH >= 2 {
                    *low_masks.add((p23l << lr) | r12l) & *high_masks.add((p23h << hr) | r12h)
                } else {
                    1
                };
                if m23 == 0 {
                    continue;
                }
                let p22l = b2_l_shift | (row12 & lm);
                let p22l_ov = *low_ov.add(p22l);
                let p22l_any = p22l_ov[0] | p22l_ov[1] | p22l_ov[2] | p22l_ov[3];
                if (any_rl & p22l_any) == 0 {
                    continue;
                }
                let p22h = b2_h_shift | (row12 >> hs);
                let p22h_ov = *high_ov.add(p22h);
                let p22h_any = p22h_ov[0] | p22h_ov[1] | p22h_ov[2] | p22h_ov[3];
                if (any_rh & p22h_any) == 0 {
                    continue;
                }
                if DEPTH <= 2 {
                    let mut m11 = ov11_mask;
                    while m11 != 0 {
                        let ov11 = m11.trailing_zeros() as usize;
                        m11 &= m11 - 1;
                        let rl_m = *r11_l_bits.get_unchecked(ov11);
                        let rh_m = *r11_h_bits.get_unchecked(ov11);
                        for v in 0..4usize {
                            if (rl_m & *p22l_ov.get_unchecked(v)) != 0
                                && (rh_m & *p22h_ov.get_unchecked(v)) != 0
                            {
                                *last_hit_slot = i12 as u16;
                                return 1;
                            }
                        }
                    }
                    continue;
                }
                let mut n_pairs = 0usize;
                let mut m11 = ov11_mask;
                while m11 != 0 {
                    let ov11 = m11.trailing_zeros() as usize;
                    m11 &= m11 - 1;
                    let rl_mask = *r11_l_bits.get_unchecked(ov11);
                    let rh_mask = *r11_h_bits.get_unchecked(ov11);
                    for v in 0..4usize {
                        let mut hit_l = rl_mask & *p22l_ov.get_unchecked(v);
                        if hit_l == 0 {
                            continue;
                        }
                        let mut hit_h = rh_mask & *p22h_ov.get_unchecked(v);
                        if hit_h == 0 {
                            continue;
                        }
                        let mut b_l = 0u64;
                        while hit_l != 0 {
                            let r11l = hit_l.trailing_zeros() as usize;
                            hit_l &= hit_l - 1;
                            b_l |= fac.low_r22_bits_w::<W>(p22l, r11l, v);
                        }
                        let mut b_h = 0u64;
                        while hit_h != 0 {
                            let r11h = hit_h.trailing_zeros() as usize;
                            hit_h &= hit_h - 1;
                            b_h |= fac.high_r22_bits_w::<W>(p22h, r11h, v);
                        }
                        *r22_pairs.get_unchecked_mut(n_pairs) = (b_l, b_h);
                        n_pairs += 1;
                    }
                }
                if n_pairs == 0 {
                    continue;
                }
                let pairs_slice = r22_pairs.get_unchecked(..n_pairs);
                let o23l = low_offs.add(p23l * low_opp + (r12l << 2));
                let o23h = high_offs.add(p23h * high_opp + (r12h << 2));
                while m23 != 0 {
                    let u = m23.trailing_zeros() as usize;
                    m23 &= m23 - 1;
                    let s23l_u8 = *o23l.add(u);
                    let t23l_u8 = *o23l.add(u + 1);
                    let s23l = usize::from(s23l_u8);
                    let len_l = fac_wrap_len(s23l_u8, t23l_u8);
                    let mut ml = *low_ov.add(l13_shift | usize::from(*e23l.add(s23l)));
                    for i23 in (s23l + 1)..(s23l + len_l) {
                        let m = *low_ov.add(l13_shift | usize::from(*e23l.add(i23)));
                        ml[0] |= m[0];
                        ml[1] |= m[1];
                        ml[2] |= m[2];
                        ml[3] |= m[3];
                    }

                    let s23h_u8 = *o23h.add(u);
                    let t23h_u8 = *o23h.add(u + 1);
                    let s23h = usize::from(s23h_u8);
                    let len_h = fac_wrap_len(s23h_u8, t23h_u8);
                    let mut mh_ov = *high_ov.add(h13_shift | usize::from(*e23h.add(s23h)));
                    for i23 in (s23h + 1)..(s23h + len_h) {
                        let m = *high_ov.add(h13_shift | usize::from(*e23h.add(i23)));
                        mh_ov[0] |= m[0];
                        mh_ov[1] |= m[1];
                        mh_ov[2] |= m[2];
                        mh_ov[3] |= m[3];
                    }

                    if pairs_match_ov64(pairs_slice, ml, mh_ov) {
                        *last_hit_slot = i12 as u16;
                        return 1;
                    }
                    if BUDGETED {
                        work += (len_l + len_h) as i64;
                        if work > budget {
                            return -1;
                        }
                    }
                }
            }
        }
        return 0;
    }

    let list11 = &scratch.la_decode11[..len11];
    let table23 = if DEPTH >= 2 {
        fac.table_ref_w::<W>(row_c2, cand)
    } else {
        0
    };

    let mut desc23 = super::tables::FactoredInner23::new_empty();
    let mut work = 0i64;
    let start_hint = usize::from(*last_hit_slot).min(list12.len() - 1);
    for step in 0..list12.len() {
        let i12 = if step == 0 {
            start_hint
        } else if step <= start_hint {
            step - 1
        } else {
            step
        };
        // SAFETY: `i12 < list12.len()`.
        let row12 = usize::from(unsafe { *list12.get_unchecked(i12) });
        if DEPTH == 2 {
            if fac.m22_w::<W>(table23, row12) == 0 {
                continue;
            }
        } else if DEPTH == 3 && !fac.prepare_inner_23_into_w::<W>(table23, row12, cand, &mut desc23)
        {
            continue;
        }
        let table22 =
            ((b2_l_shift | (row12 & lm)) as u32) | (((b2_h_shift | (row12 >> hs)) as u32) << 16);
        if DEPTH <= 2 {
            for &r11 in list11 {
                if fac.m22_w::<W>(table22, usize::from(r11)) != 0 {
                    *last_hit_slot = i12 as u16;
                    return 1;
                }
            }
            continue;
        }
        for &r11 in list11 {
            if fac.factored_inner_with_23_w::<W>(table22, usize::from(r11), &mut desc23) {
                *last_hit_slot = i12 as u16;
                return 1;
            }
        }
        if BUDGETED {
            work += len11 as i64;
            if work > budget {
                return -1;
            }
        }
    }
    0
}

fn split_build_w<const W: usize>(
    fac: &FactoredTables,
    phases: &Phases,
    sl: &mut SplitLevel,
    path_rows: &[Row],
    cand_row: usize,
    row_phase: usize,
) {
    let p = phases.period;
    let f = phases.fwd_off[row_phase];
    let d = phases.double_off[row_phase];
    let t = phases.triple_off[row_phase];
    let known13 = t >= p;
    let a1 = usize::from(path_rows[cand_row - p - f]);
    let a2 = usize::from(path_rows[cand_row - f]);
    let b1 = usize::from(path_rows[cand_row - p - d]);
    let b2 = usize::from(path_rows[cand_row - d]);
    let c2 = usize::from(path_rows[cand_row - t]);
    let c1 = if known13 {
        usize::from(path_rows[cand_row + p - t])
    } else {
        usize::from(path_rows[cand_row - p - t])
    };

    let lb = if W != 0 {
        fac_low_half_bits(W)
    } else {
        fac.low_half_bits
    };
    let hb = if W != 0 {
        fac_high_half_bits(W)
    } else {
        fac.high_half_bits
    };
    let hs = if W != 0 {
        fac_high_half_shift(W)
    } else {
        fac.high_half_shift
    };
    let lr = if W != 0 {
        fac_low_result_bits(W)
    } else {
        fac.low_result_bits
    };
    let hr = if W != 0 {
        fac_high_result_bits(W)
    } else {
        fac.high_result_bits
    };
    let lm = (1usize << lb) - 1;
    let rm = (1usize << lr) - 1;

    let low_a = ((a1 & lm) << lb) | (a2 & lm);
    let high_a = ((a1 >> hs) << hb) | (a2 >> hs);
    sl.low_a = low_a;
    sl.high_a = high_a;
    sl.low_mask_ptr = fac.low_half_masks.as_ptr().wrapping_add(low_a << lr);
    sl.high_mask_ptr = fac.high_half_masks.as_ptr().wrapping_add(high_a << hr);
    sl.b2_l = b2 & lm;
    sl.c2_l = c2 & lm;
    sl.b2_h = b2 >> hs;
    sl.c2_h = c2 >> hs;
    sl.known13 = known13;
    if known13 {
        sl.single13_l = (c1 & lm) as u8;
        sl.single13_h = (c1 >> hs) as u8;
    }

    let mut k = u64::from(known13);
    k = (k << lb) | ((b1 & lm) as u64);
    k = (k << lb) | ((b2 & lm) as u64);
    k = (k << lr) | ((a2 & rm) as u64);
    sl.ctx_l_prefix = k;
    k = (k << lb) | ((c1 & lm) as u64);
    k = (k << lb) | ((c2 & lm) as u64);
    sl.ctx_l = k;

    let mut k = u64::from(known13);
    k = (k << hb) | ((b1 >> hs) as u64);
    k = (k << hb) | ((b2 >> hs) as u64);
    k = (k << hr) | ((a2 >> lr) as u64);
    sl.ctx_h_prefix = k;
    k = (k << hb) | ((c1 >> hs) as u64);
    k = (k << hb) | ((c2 >> hs) as u64);
    sl.ctx_h = k;

    sl.built = true;
    sl.lists_built = false;
    sl.empty = false;
}

/// Second-stage split-level build: row12/row13 bucket pointers and emptiness. Deferred until a
/// candidate actually passes the `common` overlap-mask check so dead-end nodes skip these
/// half-table pointer decodes entirely.
fn split_build_lists_w<const W: usize>(
    fac: &FactoredTables,
    phases: &Phases,
    sl: &mut SplitLevel,
    path_rows: &[Row],
    cand_row: usize,
    row_phase: usize,
) {
    let p = phases.period;
    let d = phases.double_off[row_phase];
    let t = phases.triple_off[row_phase];
    let known13 = sl.known13;
    let a2 = usize::from(path_rows[cand_row - phases.fwd_off[row_phase]]);
    let b1 = usize::from(path_rows[cand_row - p - d]);
    let b2 = usize::from(path_rows[cand_row - d]);
    let c2 = usize::from(path_rows[cand_row - t]);
    let c1 = if known13 {
        usize::from(path_rows[cand_row + p - t])
    } else {
        usize::from(path_rows[cand_row - p - t])
    };

    let lb = if W != 0 {
        fac_low_half_bits(W)
    } else {
        fac.low_half_bits
    };
    let hb = if W != 0 {
        fac_high_half_bits(W)
    } else {
        fac.high_half_bits
    };
    let hs = if W != 0 {
        fac_high_half_shift(W)
    } else {
        fac.high_half_shift
    };
    let lr = if W != 0 {
        fac_low_result_bits(W)
    } else {
        fac.low_result_bits
    };
    let hr = if W != 0 {
        fac_high_result_bits(W)
    } else {
        fac.high_result_bits
    };
    let low_opp = if W != 0 {
        fac_low_offsets_per_pair(W)
    } else {
        fac.low_offsets_per_pair
    };
    let high_opp = if W != 0 {
        fac_high_offsets_per_pair(W)
    } else {
        fac.high_offsets_per_pair
    };
    let lm = (1usize << lb) - 1;
    let rm = (1usize << lr) - 1;

    let pair_b_l = ((b1 & lm) << lb) | (b2 & lm);
    let pair_b_h = ((b1 >> hs) << hb) | (b2 >> hs);
    let a2_l = a2 & rm;
    let a2_h = a2 >> lr;
    sl.list12_l = half_bucket_ptr(
        &fac.low_half_rows[pair_b_l << lb..],
        &fac.low_half_offsets[pair_b_l * low_opp..],
        fac.low_half_masks[(pair_b_l << lr) | a2_l],
        a2_l,
    );
    sl.list12_h = half_bucket_ptr(
        &fac.high_half_rows[pair_b_h << hb..],
        &fac.high_half_offsets[pair_b_h * high_opp..],
        fac.high_half_masks[(pair_b_h << hr) | a2_h],
        a2_h,
    );

    if known13 {
        sl.list13_l = (ptr::null(), 1);
        sl.list13_h = (ptr::null(), 1);
    } else {
        let pair_c_l = ((c1 & lm) << lb) | (c2 & lm);
        let pair_c_h = ((c1 >> hs) << hb) | (c2 >> hs);
        let b2_l_res = b2 & rm;
        let b2_h_res = b2 >> lr;
        sl.list13_l = half_bucket_ptr(
            &fac.low_half_rows[pair_c_l << lb..],
            &fac.low_half_offsets[pair_c_l * low_opp..],
            fac.low_half_masks[(pair_c_l << lr) | b2_l_res],
            b2_l_res,
        );
        sl.list13_h = half_bucket_ptr(
            &fac.high_half_rows[pair_c_h << hb..],
            &fac.high_half_offsets[pair_c_h * high_opp..],
            fac.high_half_masks[(pair_c_h << hr) | b2_h_res],
            b2_h_res,
        );
    }
    sl.empty = sl.list12_l.1 == 0 || sl.list12_h.1 == 0 || sl.list13_l.1 == 0 || sl.list13_h.1 == 0;
    sl.lists_built = true;
}

#[inline(always)]
fn split_half_set_w<const W: usize, const HIGH: bool>(
    fac: &FactoredTables,
    sl: &mut SplitLevel,
    r11: usize,
    set: &mut [u64; OVSET_WORDS],
) -> u16 {
    let hs = if W != 0 {
        fac_high_half_shift(W)
    } else {
        fac.high_half_shift
    };
    let bits = if HIGH {
        if W != 0 {
            fac_high_half_bits(W)
        } else {
            fac.high_half_bits
        }
    } else if W != 0 {
        fac_low_half_bits(W)
    } else {
        fac.low_half_bits
    };
    let lr = if W != 0 {
        fac_low_result_bits(W)
    } else {
        fac.low_result_bits
    };
    let rm = (1usize << lr) - 1;
    let res_bits = if HIGH {
        if W != 0 {
            fac_high_result_bits(W)
        } else {
            fac.high_result_bits
        }
    } else {
        lr
    };
    let masks: &[u8] = if HIGH {
        &fac.high_half_masks
    } else {
        &fac.low_half_masks
    };
    let rows_all: &[u8] = if HIGH {
        &fac.high_half_rows
    } else {
        &fac.low_half_rows
    };
    let offs_all: &[u8] = if HIGH {
        &fac.high_half_offsets
    } else {
        &fac.low_half_offsets
    };
    let offs_per_pair = if HIGH {
        if W != 0 {
            fac_high_offsets_per_pair(W)
        } else {
            fac.high_offsets_per_pair
        }
    } else if W != 0 {
        fac_low_offsets_per_pair(W)
    } else {
        fac.low_offsets_per_pair
    };
    let b2 = if HIGH { sl.b2_h } else { sl.b2_l };
    let c2 = if HIGH { sl.c2_h } else { sl.c2_l };

    let ov = |x: usize| -> usize { if HIGH { x & 3 } else { x >> hs } };
    let res = |x: usize| -> usize { if HIGH { x >> 1 } else { x & rm } };

    let masks_ptr = masks.as_ptr();
    let rows_ptr = rows_all.as_ptr();
    let offs_ptr = offs_all.as_ptr();

    // O23/O24/O26/O29: Bit-parallel `ov_masks` + deduplicated pre-filtered `SplitU33Cache` +
    // L1d `p22_ov` filtering + 1-load `r22_bits` whenever `res_bits <= 6` (`W <= 12`, `W = 13` low).
    if res_bits <= 6 {
        let half_idx = usize::from(HIGH);
        let cur_ctx = if HIGH { sl.ctx_h } else { sl.ctx_l };
        if sl.u33_cache[half_idx].ctx != cur_ctx {
            let list12 = sl.list12_slice::<HIGH>();
            let list13 = sl.list13_slice::<HIGH>();
            let ov_masks: &[[u64; 4]] = if HIGH {
                &fac.high_half_ov_masks
            } else {
                &fac.low_half_ov_masks
            };
            let ov_masks_ptr = ov_masks.as_ptr();
            let l12_ptr = list12.as_ptr();
            let l12_len = list12.len();
            let l13_ptr = list13.as_ptr();
            let l13_len = list13.len();
            let cache = &mut sl.u33_cache[half_idx];
            cache.plans.clear();
            cache.entries.clear();
            // SAFETY: `l12_ptr..l12_ptr+l12_len` and `l13_ptr..l13_ptr+l13_len` point into
            // immutable `FactoredTables` or `SplitLevel::single13_*` (disjoint from `u33_cache`).
            // `act13[..n_act13]` is initialized as it is filled (bounded by `s13.len() <= 128`)
            // and `r12_built[r12]` is initialized on first touch before later reads; all pair,
            // mask, offset, and row indices are bounded by `FactoredTables` allocations.
            unsafe {
                let s12 = std::slice::from_raw_parts(l12_ptr, l12_len);
                let s13 = std::slice::from_raw_parts(l13_ptr, l13_len);

                // Pre-filter `s13` against all `r12` values present in `s12` using `ov_masks`.
                let mut r12_mask = 0u64;
                for &u12_u8 in s12 {
                    r12_mask |= 1u64 << res(usize::from(u12_u8));
                }
                let mut act13 = [MaybeUninit::<(u8, u8, u64)>::uninit(); 128];
                let mut n_act13 = 0usize;
                for &u13_u8 in s13 {
                    let u13 = usize::from(u13_u8);
                    let p23 = (c2 << bits) | u13;
                    let p23_ov = *ov_masks_ptr.add(p23);
                    let p23_any = p23_ov[0] | p23_ov[1] | p23_ov[2] | p23_ov[3];
                    if (p23_any & r12_mask) != 0 {
                        act13
                            .get_unchecked_mut(n_act13)
                            .write((u13_u8, ov(u13) as u8, p23_any));
                        n_act13 += 1;
                    }
                }
                let act13 =
                    std::slice::from_raw_parts(act13.as_ptr().cast::<(u8, u8, u64)>(), n_act13);

                // Deduplicate `u12`s sharing the same `r12` (differing only in `ov12`).
                let mut r12_done_mask = 0u64;
                let mut r12_built = [MaybeUninit::<(u16, u16, u64)>::uninit(); 64];

                for &u12_u8 in s12 {
                    let u12 = usize::from(u12_u8);
                    let r12 = res(u12);
                    let ov12 = ov(u12);
                    let p22 = (b2 << bits) | u12;

                    if ((r12_done_mask >> r12) & 1) != 0 {
                        let (prev_start, prev_len, prev_any) =
                            *r12_built.get_unchecked(r12).assume_init_ref();
                        if prev_len != 0 {
                            let p22_ov = *ov_masks_ptr.add(p22);
                            let p22_any = p22_ov[0] | p22_ov[1] | p22_ov[2] | p22_ov[3];
                            if p22_any != 0 {
                                cache.plans.push(SplitU12Plan {
                                    p22_ov,
                                    p22_any,
                                    any_r22: prev_any,
                                    p22: p22 as u16,
                                    start: prev_start,
                                    len: prev_len,
                                    ov12: ov12 as u8,
                                });
                            }
                        }
                        continue;
                    }

                    let mut u33_by = [MaybeUninit::<[u64; 4]>::uninit(); 16];
                    let mut active = 0u16;
                    for &(u13_u8, ov13_u8, p23_any) in act13 {
                        if ((p23_any >> r12) & 1) == 0 {
                            continue;
                        }
                        let u13 = usize::from(u13_u8);
                        let p23 = (c2 << bits) | u13;
                        let mut m23 = *masks_ptr.add((p23 << res_bits) | r12);
                        if m23 == 0 {
                            continue;
                        }
                        let ov13 = usize::from(ov13_u8);
                        let o23 = offs_ptr.add(p23 * offs_per_pair + (r12 << 2));
                        let rows23_base = rows_ptr.add(p23 << bits);
                        let ov_base = ov_masks_ptr.add(u13 << bits);
                        while m23 != 0 {
                            let ov23 = m23.trailing_zeros() as usize;
                            m23 &= m23 - 1;
                            let s23_u8 = *o23.add(ov23);
                            let e23_u8 = *o23.add(ov23 + 1);
                            let s23 = usize::from(s23_u8);
                            let len23 = fac_wrap_len(s23_u8, e23_u8);
                            let idx16 = (ov13 << 2) | ov23;
                            let bit = 1u16 << idx16;
                            let mut acc = if (active & bit) != 0 {
                                *u33_by.get_unchecked(idx16).assume_init_ref()
                            } else {
                                active |= bit;
                                [0u64; 4]
                            };
                            for i23 in s23..(s23 + len23) {
                                let m = *ov_base.add(usize::from(*rows23_base.add(i23)));
                                acc[0] |= m[0];
                                acc[1] |= m[1];
                                acc[2] |= m[2];
                                acc[3] |= m[3];
                            }
                            u33_by.get_unchecked_mut(idx16).write(acc);
                        }
                    }
                    r12_done_mask |= 1u64 << r12;
                    if active == 0 {
                        r12_built.get_unchecked_mut(r12).write((0, 0, 0));
                        continue;
                    }
                    let start = cache.entries.len() as u16;
                    let mut plan_any = 0u64;
                    let mut act = active;
                    while act != 0 {
                        let idx16 = act.trailing_zeros() as usize;
                        act &= act - 1;
                        let ov13 = idx16 >> 2;
                        let ov23 = idx16 & 3;
                        let u = *u33_by.get_unchecked(idx16).assume_init_ref();
                        let u_any = u[0] | u[1] | u[2] | u[3];
                        if u_any != 0 {
                            plan_any |= u_any;
                            let u33 = if res_bits <= 5 {
                                SplitU33Masks {
                                    narrow: [u[0] as u32, u[1] as u32, u[2] as u32, u[3] as u32],
                                }
                            } else {
                                SplitU33Masks { wide: u }
                            };
                            cache.entries.push(SplitU33Entry {
                                u33,
                                u33_any: u_any,
                                ov13_x4: (ov13 << 2) as u8,
                                ov23: ov23 as u8,
                            });
                        }
                    }
                    let len = (cache.entries.len() as u16) - start;
                    r12_built
                        .get_unchecked_mut(r12)
                        .write((start, len, plan_any));
                    if len != 0 {
                        let p22_ov = *ov_masks_ptr.add(p22);
                        let p22_any = p22_ov[0] | p22_ov[1] | p22_ov[2] | p22_ov[3];
                        if p22_any != 0 {
                            cache.plans.push(SplitU12Plan {
                                p22_ov,
                                p22_any,
                                any_r22: plan_any,
                                p22: p22 as u16,
                                start,
                                len,
                                ov12: ov12 as u8,
                            });
                        }
                    }
                }
            }
            cache.ctx = cur_ctx;
        }

        let cache = &sl.u33_cache[half_idx];
        let entries = cache.entries.as_slice();
        let mut word_mask = 0u16;
        // SAFETY: All pair, mask, and lane indices are bounded by `FactoredTables` allocations,
        // `n_lanes <= 4`, `entries_ptr.add(start..end)` stays within `cache.entries`, and the
        // active `SplitU33Masks` union variant matches the `res_bits <= 5` layout used at build.
        unsafe {
            for plan in &cache.plans {
                if ((plan.p22_any >> r11) & 1) == 0 {
                    continue;
                }
                let raw_m22 = (((plan.p22_ov[0] >> r11) & 1) as u8)
                    | ((((plan.p22_ov[1] >> r11) & 1) as u8) << 1)
                    | ((((plan.p22_ov[2] >> r11) & 1) as u8) << 2)
                    | ((((plan.p22_ov[3] >> r11) & 1) as u8) << 3);
                let p22 = usize::from(plan.p22);
                let plan_any = plan.any_r22;
                let mut lane_b22 = [0u64; 4];
                let mut lane_shift = [0u8; 4];
                let mut n_lanes = 0usize;
                let mut mv0 = raw_m22;
                while mv0 != 0 {
                    let ov22 = mv0.trailing_zeros() as usize;
                    mv0 &= mv0 - 1;
                    let b = if HIGH {
                        fac.high_r22_bits_w::<W>(p22, r11, ov22)
                    } else {
                        fac.low_r22_bits_w::<W>(p22, r11, ov22)
                    };
                    if (b & plan_any) != 0 {
                        *lane_b22.get_unchecked_mut(n_lanes) = b;
                        *lane_shift.get_unchecked_mut(n_lanes) = (ov22 << 4) as u8;
                        n_lanes += 1;
                    }
                }
                if n_lanes == 0 {
                    continue;
                }

                let start = usize::from(plan.start);
                let end = start + usize::from(plan.len);
                let plan_ov12 = plan.ov12;
                let entries_ptr = entries.as_ptr();
                let mut ep = entries_ptr.add(start);
                let endp = entries_ptr.add(end);
                while ep != endp {
                    // Entries are emitted in ascending `(ov13, ov23)` order, so all entries
                    // sharing a `word_idx` are contiguous; load/store the set word once.
                    let ov13_x4 = (*ep).ov13_x4;
                    let word_idx = usize::from(ov13_x4 | plan_ov12);
                    let mut acc = *set.get_unchecked(word_idx);
                    loop {
                        let entry = &*ep;
                        ep = ep.add(1);
                        let s23_shift = usize::from(entry.ov23) << 2;
                        let u33_any = entry.u33_any;
                        let mut k = 0usize;
                        while k < n_lanes {
                            let b22 = *lane_b22.get_unchecked(k);
                            if (b22 & u33_any) != 0 {
                                let nib_shift =
                                    usize::from(*lane_shift.get_unchecked(k)) | s23_shift;
                                let nib = if res_bits <= 5 {
                                    u33_nibble_narrow(b22, &entry.u33.narrow)
                                } else {
                                    u33_nibble_wide(b22, &entry.u33.wide)
                                };
                                acc |= nib << nib_shift;
                            }
                            k += 1;
                        }
                        if ep == endp || (*ep).ov13_x4 != ov13_x4 {
                            break;
                        }
                    }
                    if acc != 0 {
                        *set.get_unchecked_mut(word_idx) = acc;
                        word_mask |= 1u16 << word_idx;
                    }
                }
            }
        }
        return word_mask;
    }

    let list12 = sl.list12_slice::<HIGH>();
    let list13 = sl.list13_slice::<HIGH>();
    let mut word_mask = 0u16;

    // Fallback for `res_bits > 6` (`W = 13` high half, `W = 14` both halves).
    // SAFETY: All pair, offset, row, and mask indices are bounded by `build_half_table`'s
    // allocations; every `u8` offset wrap-decode is guarded by set bits of `m22`/`m23`.
    unsafe {
        for &u12_u8 in list12 {
            let u12 = usize::from(u12_u8);
            let p22 = (b2 << bits) | u12;
            let m22 = *masks_ptr.add((p22 << res_bits) | r11);
            if m22 == 0 {
                continue;
            }
            let o22 = offs_ptr.add(p22 * offs_per_pair + (r11 << 2));
            let rows22_base = rows_ptr.add(p22 << bits);
            let mut s22_arr = [0usize; 4];
            let mut e22_arr = [0usize; 4];
            let mut mv0 = m22;
            while mv0 != 0 {
                let ov22 = mv0.trailing_zeros() as usize;
                mv0 &= mv0 - 1;
                let s22_u8 = *o22.add(ov22);
                let e22_u8 = *o22.add(ov22 + 1);
                let s22 = usize::from(s22_u8);
                *s22_arr.get_unchecked_mut(ov22) = s22;
                *e22_arr.get_unchecked_mut(ov22) = s22 + fac_wrap_len(s22_u8, e22_u8);
            }
            let r12 = res(u12);
            let ov12 = ov(u12);
            for &u13_u8 in list13 {
                let u13 = usize::from(u13_u8);
                let p23 = (c2 << bits) | u13;
                let mut m23 = *masks_ptr.add((p23 << res_bits) | r12);
                if m23 == 0 {
                    continue;
                }
                let o23 = offs_ptr.add(p23 * offs_per_pair + (r12 << 2));
                let rows23_base = rows_ptr.add(p23 << bits);
                let mut acc = 0u64;
                let mask_row_base = (u13 << bits) << res_bits;
                while m23 != 0 {
                    let ov23 = m23.trailing_zeros() as usize;
                    m23 &= m23 - 1;
                    let s23_u8 = *o23.add(ov23);
                    let e23_u8 = *o23.add(ov23 + 1);
                    let s23 = usize::from(s23_u8);
                    let len23 = fac_wrap_len(s23_u8, e23_u8);
                    let s23_shift = ov23 << 2;
                    for i23 in s23..(s23 + len23) {
                        let u23 = usize::from(*rows23_base.add(i23));
                        let mask33 = masks_ptr.add(mask_row_base + (u23 << res_bits));
                        let mut mv22 = m22;
                        while mv22 != 0 {
                            let ov22 = mv22.trailing_zeros() as usize;
                            mv22 &= mv22 - 1;
                            let s22 = *s22_arr.get_unchecked(ov22);
                            let e22 = *e22_arr.get_unchecked(ov22);
                            let mut nib = 0u8;
                            for i22 in s22..e22 {
                                let r22 = res(usize::from(*rows22_base.add(i22)));
                                nib |= *mask33.add(r22);
                                if nib == 0x0F {
                                    break;
                                }
                            }
                            acc |= u64::from(nib) << ((ov22 << 4) | s23_shift);
                        }
                    }
                }
                if acc != 0 {
                    let wi = (ov(u13) << 2) | ov12;
                    *set.get_unchecked_mut(wi) |= acc;
                    word_mask |= 1u16 << wi;
                }
            }
        }
    }
    word_mask
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn split_compute_union_w<const W: usize, const KNOWN13: bool>(
    fac: &FactoredTables,
    sl: &mut SplitLevel,
    tab: &SplitCacheTable,
    l0: &mut L0SplitTable,
    shift: u32,
    high: usize,
    ctx: u64,
    r11_slice: &[u8],
    known13_base: usize,
) -> (LocalSet, u16) {
    if r11_slice.len() == 1 {
        let key = ctx | u64::from(r11_slice[0]);
        let h = key.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let idx = (h >> shift) as usize;
        let l0_idx = (h >> L0_SPLIT_SHIFT) as usize;
        return SplitCache::lookup_direct_w::<W, KNOWN13>(
            tab,
            l0,
            key,
            idx,
            l0_idx,
            fac,
            sl,
            high,
            known13_base,
        );
    }
    const PF_DIST: usize = 4;
    let mut pf_idx = [0usize; PF_DIST];
    let mut pf_l0 = [0usize; PF_DIST];
    let pf_init = r11_slice.len().min(PF_DIST);
    for i in 0..pf_init {
        let key = ctx | u64::from(r11_slice[i]);
        let h = key.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let idx = (h >> shift) as usize;
        let l0_idx = (h >> L0_SPLIT_SHIFT) as usize;
        pf_idx[i] = idx;
        pf_l0[i] = l0_idx;
        // SAFETY: `l0_idx < L0_SPLIT_LEN`.
        let miss = unsafe { *l0.keys.get_unchecked(l0_idx) } != key;
        if miss {
            SplitCache::prefetch_cache_idx(tab, idx);
        }
    }
    let mut acc = LocalSet::ZERO;
    let mut acc_wm = 0u16;
    for (i, &r) in r11_slice.iter().enumerate() {
        let slot = i & (PF_DIST - 1);
        let cur_idx = pf_idx[slot];
        let cur_l0 = pf_l0[slot];
        if i + PF_DIST < r11_slice.len() {
            let key_n = ctx | u64::from(r11_slice[i + PF_DIST]);
            let h_n = key_n.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let idx = (h_n >> shift) as usize;
            let l0_idx = (h_n >> L0_SPLIT_SHIFT) as usize;
            pf_idx[slot] = idx;
            pf_l0[slot] = l0_idx;
            // SAFETY: `l0_idx < L0_SPLIT_LEN`.
            let miss = unsafe { *l0.keys.get_unchecked(l0_idx) } != key_n;
            if miss {
                SplitCache::prefetch_cache_idx(tab, idx);
            }
        }
        let key = ctx | u64::from(r);
        let (set, wm) = SplitCache::lookup_direct_w::<W, KNOWN13>(
            tab,
            l0,
            key,
            cur_idx,
            cur_l0,
            fac,
            sl,
            high,
            known13_base,
        );
        if wm != 0 {
            if KNOWN13 {
                set_or_into_4(&mut acc, &set, known13_base);
            } else if wm.count_ones() >= 6 {
                set_or_into(&mut acc, &set);
            } else {
                set_or_into_mask(&mut acc, &set, wm);
            }
            acc_wm |= wm;
        }
    }
    (acc, acc_wm)
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn split_intersect_long_w<const W: usize, const KNOWN13: bool, const ACCUM: bool>(
    fac: &FactoredTables,
    sl: &mut SplitLevel,
    tab: &SplitCacheTable,
    l0: &mut L0SplitTable,
    shift: u32,
    high: usize,
    ctx: u64,
    r11_slice: &[u8],
    known13_base: usize,
    target: &LocalSet,
    target_mask: u16,
    acc: &mut LocalSet,
    acc_wm: &mut u16,
) -> bool {
    const PF_DIST: usize = 4;

    if r11_slice.len() == 1 {
        let key = ctx | u64::from(r11_slice[0]);
        let h = key.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let idx = (h >> shift) as usize;
        let l0_idx = (h >> L0_SPLIT_SHIFT) as usize;
        return SplitCache::lookup_intersects_and_accum_w::<W, KNOWN13, ACCUM>(
            tab,
            l0,
            key,
            idx,
            l0_idx,
            fac,
            sl,
            high,
            known13_base,
            target,
            target_mask,
            acc,
            acc_wm,
        );
    }

    let mut pf_idx = [0usize; PF_DIST];
    let mut pf_l0 = [0usize; PF_DIST];
    let pf_init = r11_slice.len().min(PF_DIST);
    for i in 0..pf_init {
        let key = ctx | u64::from(r11_slice[i]);
        let h = key.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let idx = (h >> shift) as usize;
        let l0_idx = (h >> L0_SPLIT_SHIFT) as usize;
        pf_idx[i] = idx;
        pf_l0[i] = l0_idx;
        // SAFETY: `l0_idx < L0_SPLIT_LEN`.
        let miss = unsafe { *l0.keys.get_unchecked(l0_idx) } != key;
        if miss {
            SplitCache::prefetch_cache_idx(tab, idx);
        }
    }
    for (i, &r) in r11_slice.iter().enumerate() {
        let slot = i & (PF_DIST - 1);
        let cur_idx = pf_idx[slot];
        let cur_l0 = pf_l0[slot];
        if i + PF_DIST < r11_slice.len() {
            let key_n = ctx | u64::from(r11_slice[i + PF_DIST]);
            let h_n = key_n.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let idx = (h_n >> shift) as usize;
            let l0_idx = (h_n >> L0_SPLIT_SHIFT) as usize;
            pf_idx[slot] = idx;
            pf_l0[slot] = l0_idx;
            // SAFETY: `l0_idx < L0_SPLIT_LEN`.
            let miss = unsafe { *l0.keys.get_unchecked(l0_idx) } != key_n;
            if miss {
                SplitCache::prefetch_cache_idx(tab, idx);
            }
        }
        let key = ctx | u64::from(r);
        if SplitCache::lookup_intersects_and_accum_w::<W, KNOWN13, ACCUM>(
            tab,
            l0,
            key,
            cur_idx,
            cur_l0,
            fac,
            sl,
            high,
            known13_base,
            target,
            target_mask,
            acc,
            acc_wm,
        ) {
            return true;
        }
    }
    false
}

#[inline(always)]
fn extract_r11_from_mask(mut mask: u64, buf: &mut [MaybeUninit<u8>; 128]) -> &[u8] {
    let mut n = 0usize;
    while mask != 0 {
        let bit = mask.trailing_zeros() as u8;
        mask &= mask - 1;
        // SAFETY: `mask` has at most 64 bits set, so `n < 64 < 128`.
        unsafe {
            buf.get_unchecked_mut(n).write(bit);
        }
        n += 1;
    }
    // SAFETY: `0..n` were all initialized via `write(bit)` above.
    unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n) }
}

#[inline(always)]
fn extract_r11_from_rows_low<'a>(
    rows: &[u8],
    rm: usize,
    buf: &'a mut [MaybeUninit<u8>; 128],
) -> &'a [u8] {
    debug_assert!(rows.len() <= 128);
    for (i, &u11) in rows.iter().enumerate() {
        // SAFETY: `rows.len() <= 128` (max `2^lr` per overlap bucket).
        unsafe {
            buf.get_unchecked_mut(i)
                .write((usize::from(u11) & rm) as u8);
        }
    }
    // SAFETY: `0..rows.len()` were all initialized above.
    unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), rows.len()) }
}

#[inline(always)]
fn extract_r11_from_rows_high<'a>(rows: &[u8], buf: &'a mut [MaybeUninit<u8>; 128]) -> &'a [u8] {
    debug_assert!(rows.len() <= 128);
    for (i, &u11) in rows.iter().enumerate() {
        // SAFETY: `rows.len() <= 128` (max `2^hr` per overlap bucket).
        unsafe {
            buf.get_unchecked_mut(i).write(u11 >> 1);
        }
    }
    // SAFETY: `0..rows.len()` were all initialized above.
    unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), rows.len()) }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn look_ahead_split_loop_w<const W: usize, const KNOWN13: bool>(
    fac: &FactoredTables,
    sl: &mut SplitLevel,
    tabs: &[SplitCacheTable; 2],
    l0_tabs: &mut [L0SplitTable; 2],
    side_caches: &mut [SplitSideCache; 2],
    can_read_cache: bool,
    can_write_cache: bool,
    cand_low: usize,
    cand_high: usize,
    known13_base: usize,
    shift: u32,
    lr: usize,
    hr: usize,
    rm: usize,
    off_l: &[u8],
    off_h: &[u8],
    rows_l: &[u8],
    rows_h: &[u8],
    mut cm: u8,
) -> bool {
    // `low_a`/`high_a` are at most 16 bits for `W <= MAXWIDTH == 14`; `ctx` uses at most 40
    // bits, so both fit in one 64-bit cache key.
    let low_key = (sl.ctx_l << 16) | sl.low_a as u64;
    let high_key = (sl.ctx_h << 16) | sl.high_a as u64;
    let read_low = can_read_cache && (can_write_cache || side_caches[0].key == low_key);
    let read_high = can_read_cache && (can_write_cache || side_caches[1].key == high_key);
    if can_write_cache {
        side_caches[0].sync_key(low_key);
        side_caches[1].sync_key(high_key);
    }
    let [low_c, high_c] = side_caches;
    let mut r11_l_buf = [MaybeUninit::<u8>::uninit(); 128];
    let mut r11_h_buf = [MaybeUninit::<u8>::uninit(); 128];

    while cm != 0 {
        let v = cm.trailing_zeros() as usize;
        cm &= cm - 1;

        let low_ready = read_low && low_c.is_ready(v, cand_low);
        let high_ready = read_high && high_c.is_ready(v, cand_high);

        if low_ready && high_ready {
            // SAFETY: `v < 4`, `cand_low < 128`, `cand_high < 128`.
            let wm_l = unsafe { *low_c.word_masks.get_unchecked(v).get_unchecked(cand_low) };
            let wm_h = unsafe { *high_c.word_masks.get_unchecked(v).get_unchecked(cand_high) };
            let common_w = wm_l & wm_h;
            if common_w == 0 {
                continue;
            }
            // SAFETY: `v < 4`, `cand_low < 128`, `cand_high < 128`.
            let set_l = unsafe { low_c.unions.get_unchecked(v).get_unchecked(cand_low) };
            let set_h = unsafe { high_c.unions.get_unchecked(v).get_unchecked(cand_high) };
            let hit = if KNOWN13 {
                set_intersects_4(set_l, set_h, known13_base)
            } else if common_w.count_ones() >= 5 {
                set_intersects(set_l, set_h)
            } else {
                set_intersects_mask(set_l, set_h, common_w)
            };
            if hit {
                return true;
            }
            continue;
        }

        if low_ready {
            // SAFETY: `v < 4`, `cand_low < 128`.
            let wm_l = unsafe { *low_c.word_masks.get_unchecked(v).get_unchecked(cand_low) };
            if wm_l == 0 {
                continue;
            }
            let r11_h = if hr <= 6 {
                // SAFETY: `hr <= 6` and indices bounded by `FactoredTables`.
                let m = unsafe { fac.high_r22_bits_w::<W>(sl.high_a, cand_high, v) };
                extract_r11_from_mask(m, &mut r11_h_buf)
            } else {
                // SAFETY: `v < 4` selects valid per-pair offsets for this half's row table.
                let (hs_i, h_len) = unsafe {
                    let start = *off_h.get_unchecked(v);
                    let end = *off_h.get_unchecked(v + 1);
                    (usize::from(start), fac_wrap_len(start, end))
                };
                // SAFETY: `off_h[v..=v+1]` encodes a group within this half's row table.
                extract_r11_from_rows_high(
                    unsafe { rows_h.get_unchecked(hs_i..hs_i + h_len) },
                    &mut r11_h_buf,
                )
            };
            // SAFETY: `v < 4`, `cand_low < 128`.
            let set_l = unsafe { low_c.unions.get_unchecked(v).get_unchecked(cand_low) };
            let mut acc_h = LocalSet::ZERO;
            let mut acc_wm_h = 0u16;
            if can_write_cache {
                if split_intersect_long_w::<W, KNOWN13, true>(
                    fac,
                    sl,
                    &tabs[1],
                    &mut l0_tabs[1],
                    shift,
                    1,
                    sl.ctx_h << 8,
                    r11_h,
                    known13_base,
                    set_l,
                    wm_l,
                    &mut acc_h,
                    &mut acc_wm_h,
                ) {
                    return true;
                }
                high_c.store(v, cand_high, &acc_h, acc_wm_h, KNOWN13, known13_base);
            } else if split_intersect_long_w::<W, KNOWN13, false>(
                fac,
                sl,
                &tabs[1],
                &mut l0_tabs[1],
                shift,
                1,
                sl.ctx_h << 8,
                r11_h,
                known13_base,
                set_l,
                wm_l,
                &mut acc_h,
                &mut acc_wm_h,
            ) {
                return true;
            }
            continue;
        }

        if high_ready {
            // SAFETY: `v < 4`, `cand_high < 128`.
            let wm_h = unsafe { *high_c.word_masks.get_unchecked(v).get_unchecked(cand_high) };
            if wm_h == 0 {
                continue;
            }
            let r11_l = if lr <= 6 {
                // SAFETY: `lr <= 6` and indices bounded by `FactoredTables`.
                let m = unsafe { fac.low_r22_bits_w::<W>(sl.low_a, cand_low, v) };
                extract_r11_from_mask(m, &mut r11_l_buf)
            } else {
                // SAFETY: `v < 4` selects valid per-pair offsets for this half's row table.
                let (ls, l_len) = unsafe {
                    let start = *off_l.get_unchecked(v);
                    let end = *off_l.get_unchecked(v + 1);
                    (usize::from(start), fac_wrap_len(start, end))
                };
                // SAFETY: `off_l[v..=v+1]` encodes a group within this half's row table.
                extract_r11_from_rows_low(
                    unsafe { rows_l.get_unchecked(ls..ls + l_len) },
                    rm,
                    &mut r11_l_buf,
                )
            };
            // SAFETY: `v < 4`, `cand_high < 128`.
            let set_h = unsafe { high_c.unions.get_unchecked(v).get_unchecked(cand_high) };
            let mut acc_l = LocalSet::ZERO;
            let mut acc_wm_l = 0u16;
            if can_write_cache {
                if split_intersect_long_w::<W, KNOWN13, true>(
                    fac,
                    sl,
                    &tabs[0],
                    &mut l0_tabs[0],
                    shift,
                    0,
                    sl.ctx_l << 8,
                    r11_l,
                    known13_base,
                    set_h,
                    wm_h,
                    &mut acc_l,
                    &mut acc_wm_l,
                ) {
                    return true;
                }
                low_c.store(v, cand_low, &acc_l, acc_wm_l, KNOWN13, known13_base);
            } else if split_intersect_long_w::<W, KNOWN13, false>(
                fac,
                sl,
                &tabs[0],
                &mut l0_tabs[0],
                shift,
                0,
                sl.ctx_l << 8,
                r11_l,
                known13_base,
                set_h,
                wm_h,
                &mut acc_l,
                &mut acc_wm_l,
            ) {
                return true;
            }
            continue;
        }

        // Neither side cached: extract both `r11` slices and compute shorter side first.
        let r11_l = if lr <= 6 {
            // SAFETY: `lr <= 6` and indices bounded by `FactoredTables`.
            let m = unsafe { fac.low_r22_bits_w::<W>(sl.low_a, cand_low, v) };
            extract_r11_from_mask(m, &mut r11_l_buf)
        } else {
            // SAFETY: `v < 4` selects valid per-pair offsets for this half's row table.
            let (ls, l_len) = unsafe {
                let start = *off_l.get_unchecked(v);
                let end = *off_l.get_unchecked(v + 1);
                (usize::from(start), fac_wrap_len(start, end))
            };
            // SAFETY: `off_l[v..=v+1]` encodes a group within this half's row table.
            extract_r11_from_rows_low(
                unsafe { rows_l.get_unchecked(ls..ls + l_len) },
                rm,
                &mut r11_l_buf,
            )
        };
        let r11_h = if hr <= 6 {
            // SAFETY: `hr <= 6` and indices bounded by `FactoredTables`.
            let m = unsafe { fac.high_r22_bits_w::<W>(sl.high_a, cand_high, v) };
            extract_r11_from_mask(m, &mut r11_h_buf)
        } else {
            // SAFETY: `v < 4` selects valid per-pair offsets for this half's row table.
            let (hs_i, h_len) = unsafe {
                let start = *off_h.get_unchecked(v);
                let end = *off_h.get_unchecked(v + 1);
                (usize::from(start), fac_wrap_len(start, end))
            };
            // SAFETY: `off_h[v..=v+1]` encodes a group within this half's row table.
            extract_r11_from_rows_high(
                unsafe { rows_h.get_unchecked(hs_i..hs_i + h_len) },
                &mut r11_h_buf,
            )
        };

        let pick_low = if can_write_cache {
            r11_l.len() <= r11_h.len().saturating_mul(2)
        } else {
            r11_l.len() <= r11_h.len()
        };

        if pick_low {
            let (union_l, wm_l) = split_compute_union_w::<W, KNOWN13>(
                fac,
                sl,
                &tabs[0],
                &mut l0_tabs[0],
                shift,
                0,
                sl.ctx_l << 8,
                r11_l,
                known13_base,
            );
            if can_write_cache {
                low_c.store(v, cand_low, &union_l, wm_l, KNOWN13, known13_base);
            }
            if wm_l == 0 {
                continue;
            }
            let mut acc_h = LocalSet::ZERO;
            let mut acc_wm_h = 0u16;
            if can_write_cache {
                if split_intersect_long_w::<W, KNOWN13, true>(
                    fac,
                    sl,
                    &tabs[1],
                    &mut l0_tabs[1],
                    shift,
                    1,
                    sl.ctx_h << 8,
                    r11_h,
                    known13_base,
                    &union_l,
                    wm_l,
                    &mut acc_h,
                    &mut acc_wm_h,
                ) {
                    return true;
                }
                high_c.store(v, cand_high, &acc_h, acc_wm_h, KNOWN13, known13_base);
            } else if split_intersect_long_w::<W, KNOWN13, false>(
                fac,
                sl,
                &tabs[1],
                &mut l0_tabs[1],
                shift,
                1,
                sl.ctx_h << 8,
                r11_h,
                known13_base,
                &union_l,
                wm_l,
                &mut acc_h,
                &mut acc_wm_h,
            ) {
                return true;
            }
        } else {
            let (union_h, wm_h) = split_compute_union_w::<W, KNOWN13>(
                fac,
                sl,
                &tabs[1],
                &mut l0_tabs[1],
                shift,
                1,
                sl.ctx_h << 8,
                r11_h,
                known13_base,
            );
            if can_write_cache {
                high_c.store(v, cand_high, &union_h, wm_h, KNOWN13, known13_base);
            }
            if wm_h == 0 {
                continue;
            }
            let mut acc_l = LocalSet::ZERO;
            let mut acc_wm_l = 0u16;
            if can_write_cache {
                if split_intersect_long_w::<W, KNOWN13, true>(
                    fac,
                    sl,
                    &tabs[0],
                    &mut l0_tabs[0],
                    shift,
                    0,
                    sl.ctx_l << 8,
                    r11_l,
                    known13_base,
                    &union_h,
                    wm_h,
                    &mut acc_l,
                    &mut acc_wm_l,
                ) {
                    return true;
                }
                low_c.store(v, cand_low, &acc_l, acc_wm_l, KNOWN13, known13_base);
            } else if split_intersect_long_w::<W, KNOWN13, false>(
                fac,
                sl,
                &tabs[0],
                &mut l0_tabs[0],
                shift,
                0,
                sl.ctx_l << 8,
                r11_l,
                known13_base,
                &union_h,
                wm_h,
                &mut acc_l,
                &mut acc_wm_l,
            ) {
                return true;
            }
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn look_ahead_split_inner_w<const W: usize>(
    tables: &Tables,
    phases: &Phases,
    split_cache: &SplitCache,
    scratch: &mut WorkerScratch,
    path_rows: &[Row],
    cand_row: usize,
    row_phase: usize,
    has_more_siblings: bool,
) -> bool {
    let fac = tables
        .factored
        .as_ref()
        .expect("factored half-tables for split lookahead");
    scratch.ensure_split_level(cand_row);
    // SAFETY: `ensure_split_level` guarantees `split_levels.len() > cand_row`.
    let sl = unsafe { scratch.split_levels.get_unchecked_mut(cand_row) };
    if !sl.built {
        split_build_w::<W>(fac, phases, sl, path_rows, cand_row, row_phase);
    }
    debug_assert!(cand_row < path_rows.len());
    // SAFETY: `cand_row` is a valid row index supplied by the search path.
    let cand = usize::from(unsafe { *path_rows.get_unchecked(cand_row) });
    let lr = if W != 0 {
        fac_low_result_bits(W)
    } else {
        fac.low_result_bits
    };
    let hr = if W != 0 {
        fac_high_result_bits(W)
    } else {
        fac.high_result_bits
    };
    let lb = if W != 0 {
        fac_low_half_bits(W)
    } else {
        fac.low_half_bits
    };
    let hb = if W != 0 {
        fac_high_half_bits(W)
    } else {
        fac.high_half_bits
    };
    let hs = if W != 0 {
        fac_high_half_shift(W)
    } else {
        fac.high_half_shift
    };
    let low_opp = if W != 0 {
        fac_low_offsets_per_pair(W)
    } else {
        fac.low_offsets_per_pair
    };
    let high_opp = if W != 0 {
        fac_high_offsets_per_pair(W)
    } else {
        fac.high_offsets_per_pair
    };
    let rm = (1usize << lr) - 1;
    let cand_low = cand & rm;
    let cand_high = cand >> lr;

    // SAFETY: `split_build_w` set both mask pointers into immutable `FactoredTables` buffers at
    // `*_a << *_result_bits` with `*_a < 2^(2*half_bits)` and `cand_* < 2^result_bits`; the mask
    // buffers hold `2^(2*half_bits + result_bits)` entries, so both offsets are in bounds.
    let common = unsafe { *sl.low_mask_ptr.add(cand_low) & *sl.high_mask_ptr.add(cand_high) };
    if common == 0 {
        return false;
    }
    if !sl.lists_built {
        split_build_lists_w::<W>(fac, phases, sl, path_rows, cand_row, row_phase);
    }
    if sl.empty {
        return false;
    }

    debug_assert!(row_phase < phases.triple_off.len());
    // SAFETY: `row_phase < MAXPERIOD` is maintained by the periodic search callers.
    let is_c3 = unsafe { *phases.triple_off.get_unchecked(row_phase) } == phases.period;
    if is_c3 {
        let c1_l = cand & ((1usize << lb) - 1);
        let c1_h = cand >> hs;
        sl.single13_l = c1_l as u8;
        sl.single13_h = c1_h as u8;
        sl.ctx_l = (((sl.ctx_l_prefix << lb) | (c1_l as u64)) << lb) | (sl.c2_l as u64);
        sl.ctx_h = (((sl.ctx_h_prefix << hb) | (c1_h as u64)) << hb) | (sl.c2_h as u64);
    }
    let known13 = sl.known13;
    let known13_base = usize::from(sl.single13_h & 3) * 4;
    let low_a = sl.low_a;
    let high_a = sl.high_a;
    // SAFETY: `ensure_split_level` grows `split_side_caches` to the same capacity as
    // `split_levels`, so `cand_row` is in bounds.
    let side_slot = unsafe { scratch.split_side_caches.get_unchecked_mut(cand_row) };
    let side_caches: &mut [SplitSideCache; 2] =
        side_slot.get_or_insert_with(|| Box::new([SplitSideCache::new(), SplitSideCache::new()]));
    let l0_tabs = scratch
        .l0_split
        .get_or_insert_with(|| [L0SplitTable::new(), L0SplitTable::new()]);

    let off_l_idx = low_a * low_opp + (cand_low << 2);
    let off_h_idx = high_a * high_opp + (cand_high << 2);
    let rows_l_idx = low_a << lb;
    let rows_h_idx = high_a << hb;
    debug_assert!(off_l_idx + 4 < fac.low_half_offsets.len());
    debug_assert!(off_h_idx + 4 < fac.high_half_offsets.len());
    debug_assert!(rows_l_idx + (1usize << lb) <= fac.low_half_rows.len());
    debug_assert!(rows_h_idx + (1usize << hb) <= fac.high_half_rows.len());
    // SAFETY: `split_build_w` restricts `low_a`/`high_a` to valid pair indices and the remaining
    // offset/row slice lengths cover every `v < 4` lookup and per-pair row bucket for this half.
    let (off_l, off_h, rows_l, rows_h) = unsafe {
        (
            std::slice::from_raw_parts(
                fac.low_half_offsets.as_ptr().add(off_l_idx),
                fac.low_half_offsets.len() - off_l_idx,
            ),
            std::slice::from_raw_parts(
                fac.high_half_offsets.as_ptr().add(off_h_idx),
                fac.high_half_offsets.len() - off_h_idx,
            ),
            std::slice::from_raw_parts(fac.low_half_rows.as_ptr().add(rows_l_idx), 1usize << lb),
            std::slice::from_raw_parts(fac.high_half_rows.as_ptr().add(rows_h_idx), 1usize << hb),
        )
    };

    let tabs = split_cache.get_or_alloc();
    let can_read_cache = !is_c3;
    let can_write_cache = !is_c3 && has_more_siblings;
    if known13 {
        look_ahead_split_loop_w::<W, true>(
            fac,
            sl,
            tabs,
            l0_tabs,
            side_caches,
            can_read_cache,
            can_write_cache,
            cand_low,
            cand_high,
            known13_base,
            split_cache.shift,
            lr,
            hr,
            rm,
            off_l,
            off_h,
            rows_l,
            rows_h,
            common,
        )
    } else {
        look_ahead_split_loop_w::<W, false>(
            fac,
            sl,
            tabs,
            l0_tabs,
            side_caches,
            can_read_cache,
            can_write_cache,
            cand_low,
            cand_high,
            0,
            split_cache.shift,
            lr,
            hr,
            rm,
            off_l,
            off_h,
            rows_l,
            rows_h,
            common,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soa_split_cache_layout_alignment() {
        assert_eq!(std::mem::size_of::<SplitMeta>(), 16);
        assert_eq!(std::mem::align_of::<SplitMeta>(), 16);
        assert_eq!(std::mem::size_of::<AlignedSet>(), 128);
        assert_eq!(std::mem::align_of::<AlignedSet>(), 128);
        assert_eq!(std::mem::align_of::<LocalSet>(), 32);
    }

    #[test]
    fn simd_matches_scalar_1024bit_ops() {
        let zero = LocalSet::ZERO;
        assert!(set_is_zero(&zero));
        assert_eq!(set_is_zero(&zero), set_is_zero_scalar(&zero));
        assert!(!set_intersects(&zero, &zero));

        for bit in 0..(OVSET_WORDS * 64) {
            let mut a = LocalSet::ZERO;
            a.0[bit / 64] = 1u64 << (bit % 64);
            assert!(!set_is_zero(&a));
            assert_eq!(set_is_zero(&a), set_is_zero_scalar(&a));
            assert!(set_intersects(&a, &a));
            assert!(!set_intersects(&a, &zero));

            let mut b = LocalSet::ZERO;
            let other = (bit + 137) % (OVSET_WORDS * 64);
            b.0[other / 64] = 1u64 << (other % 64);
            assert_eq!(set_intersects(&a, &b), set_intersects_scalar(&a, &b));

            let mut acc_simd = a;
            let mut acc_scalar = a;
            set_or_into(&mut acc_simd, &b);
            set_or_into_scalar(&mut acc_scalar, &b);
            assert_eq!(acc_simd.0, acc_scalar.0);
            assert!(set_intersects(&acc_simd, &b));
        }
    }

    #[test]
    fn split_cache_slot_shift_matches_pure_port() {
        let keys: [u64; 8] = [
            0,
            1,
            u64::MAX,
            0x0123_4567_89AB_CDEF,
            0xDEAD_BEEF_CAFE_BABE,
            0x9E37_79B9_7F4A_7C15,
            1u64 << 40,
            (1u64 << 63) | 42,
        ];
        for bits in 8u32..=30 {
            let shift = 64 - bits;
            for &k in &keys {
                let expected = qfind_pure_rs::port::qfind_split_cache_slot(k, bits) as usize;
                let got = split_cache_slot_shift(k, shift);
                assert_eq!(got, expected, "mismatch for bits={bits} key={k:#x}");
            }
        }
    }
}
