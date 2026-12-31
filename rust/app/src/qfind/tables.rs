use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ptr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, AtomicPtr, AtomicU64, AtomicUsize, Ordering};

use super::params::{P_MEMLIMIT, P_NUMTHREADS, P_REORDER};
use super::rule::{RuleEval, make_flip, sort_rows};
use super::sys::{AlignedBuf, AlignedMmap, CachePadded, HUGE_PAGE_SIZE};

const TABLE_CHUNK_MIN_BYTES: usize = 8usize << 20;

/// Resolve a compile-time width `W` (when `W != 0`) or fall back to runtime width `rt` (`W == 0`).
#[inline(always)]
pub const fn eff_w<const W: usize>(rt: usize) -> usize {
    if W != 0 { W } else { rt }
}

/// Maximum width using direct flat-offset `u8` `PairTables` (`off[0..=2^w]`) without `pre[]` or
/// popcnt (O6, O14).
pub const FLAT_MAX_WIDTH: usize = 7;

/// Maximum width using `u8` data/offset `PairTables` (flat `u8` for `W <= 7`, compressed `u8` for
/// `W = 8`, compressed `u16` for `W >= 9`) (O14).
pub const U8_MAX_WIDTH: usize = 8;

#[inline(always)]
pub const fn pair_mask_u64s(w: usize) -> usize {
    ((1usize << w) + 63) >> 6
}

#[inline(always)]
pub const fn pair_mask_bytes(w: usize) -> usize {
    pair_mask_u64s(w) * 8
}

#[inline(always)]
pub const fn pair_pre_bytes(w: usize) -> usize {
    if w <= FLAT_MAX_WIDTH {
        0
    } else if w <= U8_MAX_WIDTH {
        pair_mask_u64s(w)
    } else {
        pair_mask_u64s(w) * 2
    }
}

#[inline(always)]
pub const fn pair_size_off(w: usize) -> usize {
    pair_mask_bytes(w) + pair_pre_bytes(w)
}

#[inline(always)]
pub const fn pair_hdr_words(w: usize) -> usize {
    (pair_size_off(w) + 1) >> 1
}

/// Maximum width using inline per-bucket `r22` bitmasks in Tier 1 flat `PairTables` (`<= 2 MiB`,
/// L3-resident; at `W = 7` 2048 B/table inflates working set from 4 MiB to 41 MiB).
pub const BKMASK_MAX_WIDTH: usize = 6;

/// Element byte size for per-bucket `r22` bitmasks in Tier 1 flat `PairTables` (`W <= 6`):
/// `u16` (`W <= 4`), `u32` (`W = 5`), `u64` (`W = 6`).
#[inline(always)]
pub const fn pair_bkmask_elem_bytes(w: usize) -> usize {
    if w <= 4 {
        2
    } else if w == 5 {
        4
    } else if w == 6 {
        8
    } else {
        0
    }
}

/// 8-byte-aligned byte offset of the per-bucket `r22` bitmasks inside a Tier 1 flat `PairTable`.
#[inline(always)]
pub const fn pair_bkmask_off(w: usize) -> usize {
    (pair_size_off(w) + 2 + (1usize << w) + 1 + 7) & !7
}

/// Compile-time byte offset of the `data` payload inside a Tier 1 flat `PairTable` (`W <= 7`).
#[inline(always)]
pub const fn pair_flat_data_base(w: usize) -> usize {
    if w <= BKMASK_MAX_WIDTH {
        pair_bkmask_off(w) + (1usize << w) * pair_bkmask_elem_bytes(w)
    } else {
        pair_size_off(w) + 2 + (1usize << w) + 1
    }
}

#[inline(always)]
pub const fn fac_low_half_bits(w: usize) -> usize {
    (w >> 1) + 1
}

#[inline(always)]
pub const fn fac_low_result_bits(w: usize) -> usize {
    fac_low_half_bits(w) - 1
}

#[inline(always)]
pub const fn fac_high_half_shift(w: usize) -> usize {
    fac_low_half_bits(w) - 2
}

#[inline(always)]
pub const fn fac_high_half_bits(w: usize) -> usize {
    w - fac_high_half_shift(w)
}

#[inline(always)]
pub const fn fac_high_result_bits(w: usize) -> usize {
    w - fac_low_result_bits(w)
}

#[inline(always)]
pub const fn fac_low_offsets_per_pair(w: usize) -> usize {
    (4usize << fac_low_result_bits(w)) + 1
}

#[inline(always)]
pub const fn fac_high_offsets_per_pair(w: usize) -> usize {
    (4usize << fac_high_result_bits(w)) + 1
}

/// Maximum width using prebuilt L1/L2-resident `ext33` lookup tables (`<= 128 KiB` at `W = 5`).
/// Wider widths (`W = 6`: 2 MiB, `W = 7`: 32 MiB) overflow L2/L3 and add heavy page-fault/RSS cost.
pub const EXT33_MAX_WIDTH: usize = 5;

const EXPAND_BYTE_MASK: [u64; 256] = {
    let mut t = [0u64; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut v = 0u64;
        let mut b = 0usize;
        while b < 8 {
            if ((i >> b) & 1) != 0 {
                v |= 0xFFu64 << (b * 8);
            }
            b += 1;
        }
        t[i] = v;
        i += 1;
    }
    t
};

const EXPAND_U16_MASK: [u64; 16] = {
    let mut t = [0u64; 16];
    let mut i = 0usize;
    while i < 16 {
        let mut v = 0u64;
        let mut b = 0usize;
        while b < 4 {
            if ((i >> b) & 1) != 0 {
                v |= 0xFFFFu64 << (b * 16);
            }
            b += 1;
        }
        t[i] = v;
        i += 1;
    }
    t
};

pub struct BuildScratch {
    width: usize,
    hdr_words: usize,
    pub row4_list: Vec<i32>,
    pub row3_list: Vec<i32>,
    pub bucket_count: Vec<i32>,
    pub partial_row4: Vec<i32>,
    pub tbl: Vec<u8>,
}

impl BuildScratch {
    pub fn new(width: usize, hdr_words: usize) -> Self {
        Self {
            width,
            hdr_words,
            row4_list: Vec::new(),
            row3_list: Vec::new(),
            bucket_count: Vec::new(),
            partial_row4: Vec::new(),
            tbl: Vec::new(),
        }
    }

    #[inline(always)]
    fn ensure_init(&mut self) {
        if self.bucket_count.is_empty() {
            self.init_cold();
        }
    }

    #[cold]
    #[inline(never)]
    fn init_cold(&mut self) {
        let n = 1usize << self.width;
        let base_bytes = ((2usize << self.width) + self.hdr_words + 19) * 2;
        let scratch_bytes = if self.width <= FLAT_MAX_WIDTH {
            base_bytes.max(pair_flat_data_base(self.width) + n + 64)
        } else {
            base_bytes
        };
        self.row4_list.resize(n, 0);
        self.row3_list.resize(n, 0);
        self.bucket_count.resize(n, 0);
        self.partial_row4.resize(n, 0);
        self.tbl.resize(scratch_bytes, 0);
    }
}

enum ArenaChunk {
    Mmap { _map: AlignedMmap },
    Heap { ptr: *mut u64, len: usize },
}

// SAFETY: Chunks are owned exclusively by `PairTableWriter` (behind a `Mutex`) and never moved
// or mutated after a slice is published via an `AtomicPtr` Release store.
unsafe impl Send for ArenaChunk {}

impl Drop for ArenaChunk {
    fn drop(&mut self) {
        if let ArenaChunk::Heap { ptr, len } = *self {
            // SAFETY: `ptr` and `len` came from `Box::into_raw` on a `Box<[u64]>`, and
            // `PairTables` is only dropped after all readers have finished.
            unsafe {
                drop(Box::from_raw(ptr::slice_from_raw_parts_mut(ptr, len)));
            }
        }
    }
}

struct PairTableWriter {
    chunks: Vec<ArenaChunk>,
    chunk_ptr: *mut u8,
    chunk_left: usize,
    dedupe: Vec<(u32, u32)>,
    dedupe_cap: usize,
    dedupe_count: usize,
}

// SAFETY: `PairTableWriter` is only accessed through its `Mutex`, and `chunk_ptr` points into
// the active `ArenaChunk` owned by `chunks`.
unsafe impl Send for PairTableWriter {}

/// Demand-zeroed array of `AtomicPtr<u8>` (untouched pages stay uncommitted on Linux/macOS).
struct ZeroedAtomicPtrArray {
    ptr: *mut AtomicPtr<u8>,
    len: usize,
}

// SAFETY: Every element is an `AtomicPtr<u8>` accessed atomically; `ptr` is valid for `len`
// elements for the entire lifetime of `ZeroedAtomicPtrArray`.
unsafe impl Send for ZeroedAtomicPtrArray {}
// SAFETY: Concurrent readers/writers only access elements through `AtomicPtr<u8>`.
unsafe impl Sync for ZeroedAtomicPtrArray {}

impl ZeroedAtomicPtrArray {
    fn new(len: usize) -> Self {
        let layout = Layout::array::<AtomicPtr<u8>>(len).expect("pairTable layout overflow");
        // SAFETY: `layout.size() > 0` because `len = 1 << (2 * width) >= 4`.
        let raw = unsafe { alloc_zeroed(layout) };
        if raw.is_null() {
            println!("Unable to allocate lookup table memory");
            std::process::exit(1);
        }
        Self {
            ptr: raw.cast::<AtomicPtr<u8>>(),
            len,
        }
    }

    #[inline(always)]
    fn as_slice(&self) -> &[AtomicPtr<u8>] {
        // SAFETY: `self.ptr` was allocated with `alloc_zeroed` for `self.len` `AtomicPtr<u8>`s
        // (an all-zero representation is a valid null `AtomicPtr`).
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    /// # Safety
    /// Caller must guarantee `idx < self.len`.
    #[inline(always)]
    unsafe fn get_unchecked(&self, idx: usize) -> &AtomicPtr<u8> {
        debug_assert!(idx < self.len);
        // SAFETY: Caller guarantees `idx < self.len` (`row1, row2 < 1 << width`).
        unsafe { &*self.ptr.add(idx) }
    }

    /// # Safety
    /// Caller must guarantee `idx < self.len` and that all entries were populated before
    /// read-only parallel search began (no concurrent writers).
    #[inline(always)]
    unsafe fn load_prebuilt_unchecked(&self, idx: usize) -> *const u8 {
        debug_assert!(idx < self.len);
        // SAFETY: Caller guarantees `idx < self.len` and no concurrent writers.
        unsafe { *self.ptr.add(idx).cast::<*const u8>() }
    }
}

impl Drop for ZeroedAtomicPtrArray {
    fn drop(&mut self) {
        let layout = Layout::array::<AtomicPtr<u8>>(self.len).expect("pairTable layout");
        // SAFETY: `self.ptr` was allocated with `alloc_zeroed(layout)`.
        unsafe {
            dealloc(self.ptr.cast::<u8>(), layout);
        }
    }
}

/// Dynamic view of bucket entries returned by non-const `PairTables` queries.
/// Demand-zeroed array of `AtomicU64` (untouched pages stay uncommitted on Linux/macOS).
struct ZeroedAtomicU64Array {
    ptr: *mut AtomicU64,
    len: usize,
}

// SAFETY: Every element is an `AtomicU64` accessed atomically; `ptr` is valid for `len`
// elements (or dangling when `len == 0`) for the entire lifetime of `ZeroedAtomicU64Array`.
unsafe impl Send for ZeroedAtomicU64Array {}
// SAFETY: Concurrent readers/writers only access elements through `AtomicU64`.
unsafe impl Sync for ZeroedAtomicU64Array {}

impl ZeroedAtomicU64Array {
    fn new(len: usize) -> Self {
        if len == 0 {
            return Self {
                ptr: ptr::NonNull::<AtomicU64>::dangling().as_ptr(),
                len: 0,
            };
        }
        let layout = Layout::array::<AtomicU64>(len).expect("pairMasks layout overflow");
        // SAFETY: `layout.size() > 0` because `len > 0`.
        let raw = unsafe { alloc_zeroed(layout) };
        if raw.is_null() {
            println!("Unable to allocate lookup table memory");
            std::process::exit(1);
        }
        Self {
            ptr: raw.cast::<AtomicU64>(),
            len,
        }
    }

    /// # Safety
    /// Caller must guarantee `idx < self.len`.
    #[inline(always)]
    unsafe fn get_unchecked(&self, idx: usize) -> &AtomicU64 {
        debug_assert!(idx < self.len);
        // SAFETY: Caller guarantees `idx < self.len`.
        unsafe { &*self.ptr.add(idx) }
    }

    /// # Safety
    /// Caller must guarantee `idx < self.len` and that all entries were populated before
    /// read-only parallel search began (no concurrent writers).
    #[inline(always)]
    unsafe fn load_prebuilt_unchecked(&self, idx: usize) -> u64 {
        debug_assert!(idx < self.len);
        // SAFETY: Caller guarantees `idx < self.len` and no concurrent writers.
        unsafe { *self.ptr.add(idx).cast::<u64>() }
    }
}

impl Drop for ZeroedAtomicU64Array {
    fn drop(&mut self) {
        if self.len == 0 {
            return;
        }
        let layout = Layout::array::<AtomicU64>(self.len).expect("pairMasks layout overflow");
        // SAFETY: `self.ptr` was allocated by `alloc_zeroed(layout)` in `Self::new`.
        unsafe {
            dealloc(self.ptr.cast::<u8>(), layout);
        }
    }
}

#[derive(Copy, Clone)]
pub enum PairEntries<'a> {
    U8(&'a [u8]),
    U16(&'a [u16]),
}

#[cfg(feature = "la-verify")]
impl<'a> PairEntries<'a> {
    #[inline(always)]
    pub fn len(&self) -> usize {
        match self {
            Self::U8(s) => s.len(),
            Self::U16(s) => s.len(),
        }
    }

    #[inline(always)]
    pub fn copy_into_u16(&self, dst: &mut [u16]) -> usize {
        match self {
            Self::U8(s) => {
                for (d, &v) in dst.iter_mut().zip(s.iter()) {
                    *d = u16::from(v);
                }
                s.len()
            }
            Self::U16(s) => {
                dst[..s.len()].copy_from_slice(s);
                s.len()
            }
        }
    }
}

pub struct PairTables {
    width: usize,
    flat_offsets: bool,
    use_u8: bool,
    prebuilt: bool,
    single_threaded: bool,
    mask_u64s: usize,
    mask_bytes: usize,
    size_off: usize,
    mem_limit_enabled: bool,
    mem_limit_bytes: i64,
    pair_table: ZeroedAtomicPtrArray,
    /// Dense flat copy of each pair table's `mask_u64s` header (`W <= 8`: `32 KiB` at `W=6`,
    /// `256 KiB` at `W=7`, `2 MiB` at `W=8`) so `table33` mask reads avoid chasing pointers into
    /// the multi-megabyte `PairTables` arena.
    pair_masks: ZeroedAtomicU64Array,
    /// L1-resident 1-bit-per-pair completion bitmap (`8 KiB` at `W=8`) synchronizing `pair_masks`.
    built_bits: ZeroedAtomicU64Array,
    /// Prebuilt compact `u32` `ext33`, `pair_masks`, and flat `bkmasks` for `W <= 5`
    /// (`<= 260 KiB` total at `W = 5`, plain non-atomic loads, zero pointer chasing).
    ext33_enabled: bool,
    ext33_u32: Box<[u32]>,
    bkmasks_u32: Box<[u32]>,
    pair_masks_u32: Box<[u32]>,
    /// Prebuilt L1d-resident half-row evolution & Kronecker mask tables for `W = 6..=8`
    /// (`2–16 KiB` masks + `16–128 KiB` half-evolves; built in `0.04–0.25 ms`, eliminating
    /// lazy `build_table` calls for `table33` / dead `table22` / dead `table23`).
    half_masks_ready: bool,
    low_ov_mask: Box<[[u16; 4]]>,
    high_ov_mask: Box<[[u16; 4]]>,
    low_evolve_flat: Box<[i16]>,
    high_evolve_flat: Box<[i16]>,
    /// Prebuilt L1d/L2-resident `W = 7` Kronecker `bucket_mask` half-tables (`210 KiB` total):
    /// yields the exact 128-bit `bucket_mask(row1, row2, r4)` without chasing 4 MiB `PairTables`.
    low_bkmask_ov: Box<[u8]>,
    high_bkmask_ov: Box<[u8]>,
    low_r22_u64: Box<[u64]>,
    high_r22_u16: Box<[u16]>,
    /// Prebuilt `W = 8` Kronecker `bucket_mask` half-tables (`128 KiB` total): yields the exact
    /// 256-bit `bucket_mask(row1, row2, r4)` without decoding 8 MiB `PairTables` arena buckets.
    low_bkmask_w8: Box<[u32]>,
    high_bkmask_w8: Box<[u32]>,
    /// Lock-free bump-allocated 8 MiB arena for `W <= FLAT_MAX_WIDTH` (`W <= 7`), eliminating
    /// hashing, dedupe probing, and mutex contention during lazy `build_table`.
    _fast_chunk: Option<ArenaChunk>,
    fast_base: *mut u8,
    fast_cap: usize,
    fast_off: CachePadded<AtomicUsize>,
    writer: CachePadded<Mutex<PairTableWriter>>,
}

// SAFETY: `fast_base` points into `fast_chunk` (or null when `fast_cap == 0`) and is only
// written to disjoint bump-allocated ranges via `fast_off.fetch_add`.
unsafe impl Send for PairTables {}
// SAFETY: Concurrent readers/writers synchronize via `fast_off`, `pair_table`, `pair_masks`,
// `built_bits`, `ext33`/`ext33_valid`, `low/high_evolve`+`_valid`, and `writer` mutex.
unsafe impl Sync for PairTables {}

impl PairTables {
    pub fn new(
        width: usize,
        mem_limit_param: i32,
        mem_limit_bytes: i64,
        memusage: &AtomicI64,
    ) -> Self {
        let flat_offsets = width <= FLAT_MAX_WIDTH;
        let use_u8 = width <= U8_MAX_WIDTH;
        let mask_u64s = pair_mask_u64s(width);
        let mask_bytes = pair_mask_bytes(width);
        let size_off = pair_size_off(width);
        let pair_len = 1usize << (width * 2);
        let pair_table = ZeroedAtomicPtrArray::new(pair_len);
        let (pair_masks, built_bits) = if use_u8 {
            (
                ZeroedAtomicU64Array::new(pair_len * mask_u64s),
                ZeroedAtomicU64Array::new((pair_len + 63) >> 6),
            )
        } else {
            (ZeroedAtomicU64Array::new(0), ZeroedAtomicU64Array::new(0))
        };
        let ext33_enabled = width <= EXT33_MAX_WIDTH && mem_limit_param < 0;
        let (dedupe, dedupe_cap, dedupe_mem) = if flat_offsets {
            (Vec::new(), 0usize, 0usize)
        } else {
            let cap = 1024usize;
            (
                vec![(0u32, 0u32); cap],
                cap,
                cap * std::mem::size_of::<(u32, u32)>(),
            )
        };
        let added = ((std::mem::size_of::<*mut u8>() << (width * 2)) + dedupe_mem) as i64;
        memusage.fetch_add(added, Ordering::Relaxed);

        let (fast_chunk, fast_base, fast_cap) = if flat_offsets {
            let bytes = TABLE_CHUNK_MIN_BYTES;
            let chunk = if let Some(map) = AlignedMmap::new_zeroed_4k(bytes) {
                let p = map.as_mut_ptr();
                let cap = map.len();
                (Some(ArenaChunk::Mmap { _map: map }), p, cap)
            } else {
                let u64_len = bytes / 8;
                let boxed = vec![0u64; u64_len].into_boxed_slice();
                let ptr = Box::into_raw(boxed).cast::<u64>();
                (
                    Some(ArenaChunk::Heap { ptr, len: u64_len }),
                    ptr.cast::<u8>(),
                    u64_len * 8,
                )
            };
            let total_mem = memusage.fetch_add(chunk.2 as i64, Ordering::Relaxed) + chunk.2 as i64;
            if mem_limit_param >= 0 && total_mem > mem_limit_bytes {
                println!("Aborting due to excessive memory usage");
                std::process::exit(1);
            }
            chunk
        } else {
            (None, ptr::null_mut(), 0)
        };

        Self {
            width,
            flat_offsets,
            use_u8,
            prebuilt: false,
            single_threaded: false,
            mask_u64s,
            mask_bytes,
            size_off,
            mem_limit_enabled: mem_limit_param >= 0,
            mem_limit_bytes,
            pair_table,
            pair_masks,
            built_bits,
            ext33_enabled,
            ext33_u32: Box::new([]),
            bkmasks_u32: Box::new([]),
            pair_masks_u32: Box::new([]),
            half_masks_ready: false,
            low_ov_mask: Box::new([]),
            high_ov_mask: Box::new([]),
            low_evolve_flat: Box::new([]),
            high_evolve_flat: Box::new([]),
            low_bkmask_ov: Box::new([]),
            high_bkmask_ov: Box::new([]),
            low_r22_u64: Box::new([]),
            high_r22_u16: Box::new([]),
            low_bkmask_w8: Box::new([]),
            high_bkmask_w8: Box::new([]),
            _fast_chunk: fast_chunk,
            fast_base,
            fast_cap,
            fast_off: CachePadded::new(AtomicUsize::new(0)),
            writer: CachePadded::new(Mutex::new(PairTableWriter {
                chunks: Vec::new(),
                chunk_ptr: ptr::null_mut(),
                chunk_left: 0,
                dedupe,
                dedupe_cap,
                dedupe_count: 0,
            })),
        }
    }

    pub fn set_single_threaded(&mut self, single_threaded: bool) {
        self.single_threaded = single_threaded;
    }

    /// Prebuild L1d-resident half-row evolution & Kronecker mask tables for `W = 6..=8`
    /// (`<= 16 KiB` masks + `<= 128 KiB` half-evolves, `< 0.25 ms` at startup).
    pub fn init_half_masks(&mut self, rule_eval: &RuleEval) {
        let w = self.width;
        if !(6..=U8_MAX_WIDTH).contains(&w) || self.half_masks_ready {
            return;
        }
        let lowbitcount = (w >> 1) + 1;
        let low_res_bits = lowbitcount - 1;
        let hibitcount = ((w + 1) >> 1) + 1;
        let hi_res_bits = hibitcount - 1;
        let hishift = lowbitcount - 2;
        let lowcount = 1usize << lowbitcount;
        let hicount = 1usize << hibitcount;
        let low_pairs = 1usize << (2 * lowbitcount);
        let hi_pairs = 1usize << (2 * hibitcount);
        let lm = lowcount - 1;
        let hm = hicount - 1;

        let mut low_evolve = vec![0i16; low_pairs << lowbitcount];
        let mut low_ov = vec![[0u16; 4]; low_pairs];
        let mut low_buf = vec![0i32; lowcount];
        let build_w7_bk = w == 7;
        let build_w8_bk = w == U8_MAX_WIDTH;
        let mut low_bkmask_w8 = if build_w8_bk {
            vec![0u32; low_pairs << low_res_bits]
        } else {
            Vec::new()
        };
        let mut low_bkmask_ov = if build_w7_bk {
            vec![0u8; low_pairs << low_res_bits]
        } else {
            Vec::new()
        };
        let mut low_r22_u64 = if build_w7_bk {
            vec![0u64; (low_pairs << low_res_bits) << 2]
        } else {
            Vec::new()
        };
        for (lp, ov_slot) in low_ov.iter_mut().enumerate() {
            let r1l = (lp >> lowbitcount) as i32;
            let r2l = (lp & lm) as i32;
            rule_eval.evolve_row_low_batch(r1l, r2l, low_res_bits, &mut low_buf);
            let base = lp << lowbitcount;
            let mut ov_m = [0u16; 4];
            for (r3l, &v) in low_buf.iter().enumerate() {
                low_evolve[base + r3l] = v as i16;
                if v >= 0 {
                    let ov = r3l >> hishift;
                    let r4l = v as usize;
                    ov_m[ov] |= 1u16 << r4l;
                    if build_w7_bk {
                        let il = (lp << 3) | r4l;
                        low_bkmask_ov[il] |= 1u8 << ov;
                        low_r22_u64[(il << 2) | ov] |= 0x0101_0101_0101_0101u64 << (r3l & 7);
                    } else if build_w8_bk {
                        let il = (lp << low_res_bits) | r4l;
                        low_bkmask_w8[il] |= 1u32 << r3l;
                    }
                }
            }
            *ov_slot = ov_m;
        }

        let mut high_evolve = vec![0i16; hi_pairs << hibitcount];
        let mut high_ov = vec![[0u16; 4]; hi_pairs];
        let mut hi_buf = vec![0i32; hicount];
        let mut high_bkmask_w8 = if build_w8_bk {
            vec![0u32; hi_pairs << hi_res_bits]
        } else {
            Vec::new()
        };
        let mut high_bkmask_ov = if build_w7_bk {
            vec![0u8; hi_pairs << hi_res_bits]
        } else {
            Vec::new()
        };
        let mut high_r22_u16 = if build_w7_bk {
            vec![0u16; (hi_pairs << hi_res_bits) << 2]
        } else {
            Vec::new()
        };
        for (hp, ov_slot) in high_ov.iter_mut().enumerate() {
            let r1h = ((hp >> hibitcount) << hishift) as i32;
            let r2h = ((hp & hm) << hishift) as i32;
            rule_eval.evolve_row_high_batch(r1h, r2h, hishift, hi_res_bits, &mut hi_buf);
            let base = hp << hibitcount;
            let mut ov_m = [0u16; 4];
            for (r3h, &v) in hi_buf.iter().enumerate() {
                high_evolve[base + r3h] = v as i16;
                if v >= 0 {
                    let r4_h = (v as usize) >> low_res_bits;
                    let ov = r3h & 3;
                    ov_m[ov] |= 1u16 << r4_h;
                    if build_w7_bk {
                        let ih = (hp << 4) | r4_h;
                        high_bkmask_ov[ih] |= 1u8 << ov;
                        high_r22_u16[(ih << 2) | ov] |= 1u16 << (r3h >> 1);
                    } else if build_w8_bk {
                        let ih = (hp << hi_res_bits) | r4_h;
                        high_bkmask_w8[ih] |= 1u32 << r3h;
                    }
                }
            }
            *ov_slot = ov_m;
        }

        self.low_evolve_flat = low_evolve.into_boxed_slice();
        self.high_evolve_flat = high_evolve.into_boxed_slice();
        self.low_ov_mask = low_ov.into_boxed_slice();
        self.high_ov_mask = high_ov.into_boxed_slice();
        if build_w7_bk {
            self.low_bkmask_ov = low_bkmask_ov.into_boxed_slice();
            self.high_bkmask_ov = high_bkmask_ov.into_boxed_slice();
            self.low_r22_u64 = low_r22_u64.into_boxed_slice();
            self.high_r22_u16 = high_r22_u16.into_boxed_slice();
        } else if build_w8_bk {
            self.low_bkmask_w8 = low_bkmask_w8.into_boxed_slice();
            self.high_bkmask_w8 = high_bkmask_w8.into_boxed_slice();
        }
        self.half_masks_ready = true;
    }

    #[inline(always)]
    pub fn has_w7_bkmask(&self) -> bool {
        self.width == 7 && self.half_masks_ready
    }

    /// Compute the exact 128-bit `bucket_mask(row1, row2, r4)` for `W = 7` from prebuilt
    /// L1d/L2-resident half-tables (`210 KiB` total), given pre-shifted half-pair bases
    /// `p_l3 = p_l << 3` (`p_l = ((row1 & 15) << 4) | (row2 & 15)`) and
    /// `p_h4 = p_h << 4` (`p_h = ((row1 >> 2) << 5) | (row2 >> 2)`).
    #[inline(always)]
    pub fn kronecker_bkmask_w7_bases(&self, p_l3: usize, p_h4: usize, r4: usize) -> (u64, u64) {
        debug_assert_eq!(self.width, 7);
        debug_assert!(self.half_masks_ready && p_l3 < 2048 && p_h4 < 16384 && r4 < 128);
        let il = p_l3 | (r4 & 7);
        let ih = p_h4 | (r4 >> 3);
        // SAFETY: `il < 2048`, `ih < 16384`, `((il << 2) | ov) < 8192`, `((ih << 2) | ov) < 65536`.
        unsafe {
            let mut ov_m =
                *self.low_bkmask_ov.get_unchecked(il) & *self.high_bkmask_ov.get_unchecked(ih);
            let mut m0 = 0u64;
            let mut m1 = 0u64;
            let bl_base = il << 2;
            let bh_base = ih << 2;
            while ov_m != 0 {
                let ov = ov_m.trailing_zeros() as usize;
                ov_m &= ov_m - 1;
                let rep = *self.low_r22_u64.get_unchecked(bl_base | ov);
                let bh = usize::from(*self.high_r22_u16.get_unchecked(bh_base | ov));
                m0 |= rep & *EXPAND_BYTE_MASK.get_unchecked(bh & 0xFF);
                m1 |= rep & *EXPAND_BYTE_MASK.get_unchecked(bh >> 8);
            }
            (m0, m1)
        }
    }

    /// Compute the exact 128-bit `bucket_mask(row1, row2, r4)` for `W = 7` from pre-split
    /// half-pair indices `p_l = ((row1 & 15) << 4) | (row2 & 15)` and
    /// `p_h = ((row1 >> 2) << 5) | (row2 >> 2)`.
    #[cfg(any(test, feature = "la-verify"))]
    #[inline(always)]
    pub fn kronecker_bkmask_w7_pairs(&self, p_l: usize, p_h: usize, r4: usize) -> (u64, u64) {
        self.kronecker_bkmask_w7_bases(p_l << 3, p_h << 4, r4)
    }

    /// Compute the exact 128-bit `bucket_mask(row1, row2, r4)` for `W = 7`.
    #[cfg(any(test, feature = "la-verify"))]
    #[inline(always)]
    pub fn kronecker_bkmask_w7(&self, row1: usize, row2: usize, r4: usize) -> (u64, u64) {
        let p_l = ((row1 & 15) << 4) | (row2 & 15);
        let p_h = ((row1 >> 2) << 5) | (row2 >> 2);
        self.kronecker_bkmask_w7_pairs(p_l, p_h, r4)
    }

    #[inline(always)]
    pub fn has_w8_bkmask(&self) -> bool {
        self.width == U8_MAX_WIDTH && self.half_masks_ready
    }

    /// Compute the exact 256-bit `bucket_mask(row1, row2, r4)` for `W = 8` from prebuilt
    /// L2-resident Kronecker half-tables (`128 KiB` total).
    #[inline(always)]
    pub fn kronecker_bkmask_w8(&self, row1: usize, row2: usize, r4: usize) -> [u64; 4] {
        debug_assert_eq!(self.width, U8_MAX_WIDTH);
        debug_assert!(self.half_masks_ready && row1 < 256 && row2 < 256 && r4 < 256);
        let lp = ((row1 & 31) << 5) | (row2 & 31);
        let hp = ((row1 >> 3) << 5) | (row2 >> 3);
        // SAFETY: `lp < 1024`, `r4 & 15 < 16`, `hp < 1024`, `r4 >> 4 < 16`, and both tables
        // have `1024 * 16 == 16384` entries when built for `W = 8`.
        unsafe {
            let lm = *self.low_bkmask_w8.get_unchecked((lp << 4) | (r4 & 15));
            let hm = *self.high_bkmask_w8.get_unchecked((hp << 4) | (r4 >> 4));
            let mut res = [0u64; 4];
            let mut mh = hm;
            while mh != 0 {
                let h = mh.trailing_zeros() as usize;
                mh &= mh - 1;
                let chunk = ((lm >> ((h & 3) << 3)) & 0xFF) as u64;
                res[h >> 3] |= chunk << ((h & 7) << 3);
            }
            res
        }
    }

    #[inline(always)]
    pub fn is_prebuilt(&self) -> bool {
        self.prebuilt
    }

    #[inline(always)]
    pub fn is_prebuilt_fast(&self) -> bool {
        self.prebuilt
            && self.width <= FLAT_MAX_WIDTH
            && (self.width > EXT33_MAX_WIDTH || self.ext33_enabled)
    }

    /// Deferred parallel prebuild of all remaining `W <= FLAT_MAX_WIDTH` (`W = 6, 7`) pair tables
    /// right before the first `deepen()`, amortizing ~1-3 ms over multi-second searches while adding
    /// 0 ms to short BFS-only runs and eliminating `Acquire`/`built_bits` overhead in DFS.
    pub fn finish_prebuild_parallel(
        &mut self,
        num_threads: usize,
        rule_eval: &RuleEval,
        row_order: &[u16],
        memusage: &AtomicI64,
    ) {
        if self.prebuilt || self.width > FLAT_MAX_WIDTH || self.mem_limit_enabled {
            return;
        }
        let w = self.width;
        let n = 1usize << w;
        let hdr_words = pair_hdr_words(w);
        let workers = num_threads.max(1);
        if workers > 1 && w >= 6 {
            let this: &Self = self;
            let rows_per = n.div_ceil(workers);
            std::thread::scope(|s| {
                for tid in 0..workers {
                    let r1_start = tid * rows_per;
                    let r1_end = (r1_start + rows_per).min(n);
                    if r1_start >= r1_end {
                        continue;
                    }
                    s.spawn(move || {
                        let mut scratch = BuildScratch::new(w, hdr_words);
                        let pt = this.pair_table.as_slice();
                        for r1 in r1_start..r1_end {
                            let base = r1 << w;
                            for r2 in 0..n {
                                if pt[base | r2].load(Ordering::Relaxed).is_null() {
                                    let _ = this.build_table(
                                        r1,
                                        r2,
                                        rule_eval,
                                        row_order,
                                        &mut scratch,
                                        memusage,
                                    );
                                }
                            }
                        }
                    });
                }
            });
        } else {
            let mut scratch = BuildScratch::new(w, hdr_words);
            let pt = self.pair_table.as_slice();
            for r1 in 0..n {
                let base = r1 << w;
                for r2 in 0..n {
                    if pt[base | r2].load(Ordering::Relaxed).is_null() {
                        let _ =
                            self.build_table(r1, r2, rule_eval, row_order, &mut scratch, memusage);
                    }
                }
            }
        }
        self.prebuilt = true;
    }

    /// Prebuild all `1 << (2 * width)` pair tables at startup for `W <= 5` (`<= 1,024` pairs,
    /// `< 1 ms`) so hot lookups execute a plain non-atomic pointer load without penalizing short
    /// `W = 6..=7` searches (O14).
    pub fn prebuild_all(&mut self, rule_eval: &RuleEval, row_order: &[u16], memusage: &AtomicI64) {
        if self.width > 5 {
            return;
        }
        let n = 1usize << self.width;
        let mut scratch = BuildScratch::new(self.width, pair_hdr_words(self.width));
        for row1 in 0..n {
            for row2 in 0..n {
                let _ = self.build_table(row1, row2, rule_eval, row_order, &mut scratch, memusage);
            }
        }
        let w = self.width;
        let pair_len = 1usize << (2 * w);
        let mut pair_masks_u32 = vec![0u32; pair_len];
        let mut bkmasks_u32 = vec![0u32; pair_len << w];
        for (pair, pm_slot) in pair_masks_u32.iter_mut().enumerate() {
            // SAFETY: All `1 << (2 * w)` pair tables were just built single-threaded above.
            let t = unsafe { self.pair_table.load_prebuilt_unchecked(pair) };
            // SAFETY: `pair < self.pair_masks.len()` (`mask_u64s == 1` for `w <= 5`).
            *pm_slot =
                unsafe { self.pair_masks.get_unchecked(pair) }.load(Ordering::Relaxed) as u32;
            let bk_base = pair << w;
            for r4 in 0..n {
                // SAFETY: `t` is valid, `w <= 5 <= BKMASK_MAX_WIDTH`, `r4 < n`.
                bkmasks_u32[bk_base + r4] = unsafe { self.bucket_mask_u64_w::<0>(t, r4) } as u32;
            }
        }
        if self.ext33_enabled {
            let mut ext33_u32 = vec![0u32; pair_len << w];
            for row_c2 in 0..n {
                for row13 in 0..n {
                    let pair = (row_c2 << w) | row13;
                    // SAFETY: All `1 << (2 * w)` pair tables were just built single-threaded above.
                    let t23 = unsafe { self.pair_table.load_prebuilt_unchecked(pair) };
                    let dst_base = pair << w;
                    for row12 in 0..n {
                        // SAFETY: `t23` is valid, `w <= 5 <= U8_MAX_WIDTH`, `row12 < n`.
                        let l23 = unsafe { self.bucket_entries_u8_w::<0>(t23, row12) };
                        let mut acc = 0u32;
                        for &r23 in l23 {
                            let m_idx = (row13 << w) | usize::from(r23);
                            acc |= pair_masks_u32[m_idx];
                        }
                        ext33_u32[dst_base + row12] = acc;
                    }
                }
            }
            self.ext33_u32 = ext33_u32.into_boxed_slice();
        }
        self.pair_masks_u32 = pair_masks_u32.into_boxed_slice();
        self.bkmasks_u32 = bkmasks_u32.into_boxed_slice();
        self.prebuilt = true;
    }

    #[inline(always)]
    pub fn table_for(
        &self,
        row1: usize,
        row2: usize,
        rule_eval: &RuleEval,
        row_order: &[u16],
        scratch: &mut BuildScratch,
        memusage: &AtomicI64,
    ) -> *const u8 {
        self.table_for_w::<0>(row1, row2, rule_eval, row_order, scratch, memusage)
    }

    /// # Safety
    /// `ptr` must be an 8-byte-aligned table pointer returned by `self.table_for*`.
    #[inline(always)]
    pub unsafe fn table_bytes(&self, ptr: *const u8) -> &[u8] {
        // SAFETY: `ptr` is 8-byte aligned, produced by `build_table` from an immutable chunk,
        // and stores its total byte length as `u16` at `ptr.add(self.size_off)` (2-byte aligned).
        unsafe {
            let len = usize::from(ptr.add(self.size_off).cast::<u16>().read());
            std::slice::from_raw_parts(ptr, len)
        }
    }

    /// # Safety
    /// `ptr` must be an 8-byte-aligned table pointer returned by `self.table_for*`, and
    /// `word_idx < self.mask_u64s`.
    #[inline(always)]
    pub unsafe fn table_mask_u64(&self, ptr: *const u8, word_idx: usize) -> u64 {
        debug_assert!(word_idx < self.mask_u64s);
        // SAFETY: `ptr` is 8-byte aligned and begins with `self.mask_u64s` `u64` mask words.
        unsafe { *ptr.cast::<u64>().add(word_idx) }
    }

    /// # Safety
    /// `ptr` must be a valid table pointer from `self`, and `r < (1 << self.width)`.
    #[cfg(any(test, feature = "la-verify"))]
    #[inline(always)]
    pub unsafe fn has_row(&self, ptr: *const u8, r: usize) -> bool {
        debug_assert!(r < (1usize << self.width));
        // SAFETY: Caller guarantees `ptr` is valid and `r >> 6 < self.mask_u64s`.
        let word = unsafe { self.table_mask_u64(ptr, r >> 6) };
        ((word >> (r & 63)) & 1) != 0
    }

    /// # Safety
    /// `ptr` must be a valid table pointer from `self`, and `r < (1 << self.width)`.
    #[inline(always)]
    pub unsafe fn bucket_find(&self, ptr: *const u8, r: usize) -> (usize, usize) {
        debug_assert!(r < (1usize << self.width));
        if self.flat_offsets {
            if self.width == 6 {
                // Compressed `W = 6`: `mask: u64` (0..8), `size: u16` (8..10), `off_base: u16`
                // (10..12), `data_base: u16` (12..14), `bkmask: [u64; K]` (16..off_base),
                // `off: [u8; K+1]` (off_base..data_base), `data: [u8]` (data_base..).
                // SAFETY: `ptr` is 8-byte aligned and starts with `mask: u64`.
                let mask = unsafe { *ptr.cast::<u64>() };
                if ((mask >> r) & 1) == 0 {
                    return (0, 0);
                }
                let rank = (mask & ((1u64 << r) - 1)).count_ones() as usize;
                // SAFETY: Non-empty bucket guaranteed by `mask`; header stores `off_base`/`data_base`.
                unsafe {
                    let off_base = usize::from(ptr.add(10).cast::<u16>().read());
                    let data_base = usize::from(ptr.add(12).cast::<u16>().read());
                    let start = usize::from(*ptr.add(off_base + rank));
                    let end = usize::from(*ptr.add(off_base + rank + 1));
                    (data_base + start, end - start)
                }
            } else {
                let off_base = self.size_off + 2;
                let data_base = pair_flat_data_base(self.width);
                // SAFETY: Flat `u8` table (`W <= 5` and `W = 7`) stores data-relative `off[0..=N]` at `off_base`.
                unsafe {
                    let start = usize::from(*ptr.add(off_base + r));
                    let end = usize::from(*ptr.add(off_base + r + 1));
                    (data_base + start, end - start)
                }
            }
        } else if self.use_u8 {
            // Compressed `u8` (`W = 8`): fused `has_row` + `bucket_rank` in one `u64` load.
            let word_idx = r >> 6;
            // SAFETY: Caller guarantees `ptr` is valid and `word_idx < self.mask_u64s`.
            let chunk = unsafe { self.table_mask_u64(ptr, word_idx) };
            let bit = r & 63;
            if ((chunk >> bit) & 1) == 0 {
                return (0, 0);
            }
            // SAFETY: `W = 8` header has `pre: [u8; 4]` at `mask_bytes`, `table_size: u16` at
            // `size_off`, `data_base: u16` at `size_off + 2`, and `off: [u8]` at `size_off + 4`.
            unsafe {
                let pre = usize::from(*ptr.add(self.mask_bytes + word_idx));
                let idx = pre + (chunk & ((1u64 << bit) - 1)).count_ones() as usize;
                let data_base = usize::from(ptr.add(self.size_off + 2).cast::<u16>().read());
                let off_base = self.size_off + 4;
                let start = usize::from(*ptr.add(off_base + idx));
                let end_raw = usize::from(*ptr.add(off_base + idx + 1));
                let len = (end_raw.wrapping_sub(start).wrapping_sub(1) & 255) + 1;
                (data_base + start, len)
            }
        } else {
            // Compressed `u16` (`W >= 9`): fused `has_row` + `bucket_rank` in one `u64` load.
            let word_idx = r >> 6;
            // SAFETY: Caller guarantees `ptr` is valid and `word_idx < self.mask_u64s`.
            let chunk = unsafe { self.table_mask_u64(ptr, word_idx) };
            let bit = r & 63;
            if ((chunk >> bit) & 1) == 0 {
                return (0, 0);
            }
            // SAFETY: `W >= 9` header has `pre: [u16]` at `mask_bytes`, `table_size: u16` at
            // `size_off`, and `off: [u16]` (u16-element offsets from `ptr`) at `size_off + 2`.
            unsafe {
                let pre = usize::from(ptr.add(self.mask_bytes).cast::<u16>().add(word_idx).read());
                let idx = pre + (chunk & ((1u64 << bit) - 1)).count_ones() as usize;
                let off_ptr = ptr.add(self.size_off + 2).cast::<u16>();
                let start = usize::from(*off_ptr.add(idx));
                let end = usize::from(*off_ptr.add(idx + 1));
                (start, end - start)
            }
        }
    }

    /// # Safety
    /// `ptr` must be a valid table pointer from `self`, and `r < (1 << self.width)`.
    #[inline(always)]
    pub unsafe fn bucket_entries<'a>(&self, ptr: *const u8, r: usize) -> PairEntries<'a> {
        // SAFETY: Caller guarantees `ptr` is valid and `r < (1 << self.width)`.
        let (start, len) = unsafe { self.bucket_find(ptr, r) };
        if len == 0 {
            PairEntries::U8(&[])
        } else if self.use_u8 {
            // SAFETY: `start..start + len` is a valid byte range inside the immutable arena table.
            PairEntries::U8(unsafe { std::slice::from_raw_parts(ptr.add(start), len) })
        } else {
            // SAFETY: `start..start + len` is a valid `u16` range inside the 8-byte-aligned arena table.
            PairEntries::U16(unsafe {
                std::slice::from_raw_parts(ptr.cast::<u16>().add(start), len)
            })
        }
    }

    /// 1-load `ext33(row_c2, row13, row12) = OR_{r23 in bucket(c2, row13, row12)} mask(row13, r23)`
    /// for `W <= EXT33_MAX_WIDTH` (`W <= 5`, prebuilt compact `u32`, `<= 128 KiB`).
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub fn ext33_for_w<const W: usize>(
        &self,
        row_c2: usize,
        row13: usize,
        row12: usize,
        rule_eval: &RuleEval,
        row_order: &[u16],
        scratch: &mut BuildScratch,
        memusage: &AtomicI64,
    ) -> u64 {
        self.ext33_for_p::<W, false>(
            row_c2, row13, row12, rule_eval, row_order, scratch, memusage,
        )
    }

    /// `const PREBUILT`-specialized `ext33` lookup (`PREBUILT == true` compiles to a single `u32` load).
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub fn ext33_for_p<const W: usize, const PREBUILT: bool>(
        &self,
        row_c2: usize,
        row13: usize,
        row12: usize,
        rule_eval: &RuleEval,
        row_order: &[u16],
        scratch: &mut BuildScratch,
        memusage: &AtomicI64,
    ) -> u64 {
        let w = eff_w::<W>(self.width);
        debug_assert_eq!(self.width, w);
        debug_assert!(w <= EXT33_MAX_WIDTH);
        let mask = (1usize << w) - 1;
        debug_assert!(row_c2 <= mask && row13 <= mask && row12 <= mask);
        let rc2 = row_c2 & mask;
        let r13 = row13 & mask;
        let r12 = row12 & mask;
        if PREBUILT || (self.ext33_enabled && self.prebuilt) {
            debug_assert!(self.ext33_enabled && self.prebuilt);
            let slot = (((rc2 << w) | r13) << w) | r12;
            // SAFETY: `slot < (1 << (3 * w)) == self.ext33_u32.len()` when `prebuilt && ext33_enabled`.
            return u64::from(unsafe { *self.ext33_u32.get_unchecked(slot) });
        }
        self.compute_ext33_uncached::<W>(rc2, r13, r12, rule_eval, row_order, scratch, memusage)[0]
    }

    /// Zero-pointer-chase flat `bucket_mask` lookup for prebuilt `W <= 5` (`<= 128 KiB` `u32`).
    #[inline(always)]
    pub fn bucket_mask_flat_w<const W: usize>(&self, row1: usize, row2: usize, r4: usize) -> u64 {
        let w = eff_w::<W>(self.width);
        debug_assert!(self.prebuilt && w <= EXT33_MAX_WIDTH);
        let mask = (1usize << w) - 1;
        let slot = ((((row1 & mask) << w) | (row2 & mask)) << w) | (r4 & mask);
        // SAFETY: `slot < (1 << (3 * w)) == self.bkmasks_u32.len()` when `prebuilt && w <= 5`.
        u64::from(unsafe { *self.bkmasks_u32.get_unchecked(slot) })
    }

    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn compute_ext33_uncached<const W: usize>(
        &self,
        row_c2: usize,
        row13: usize,
        row12: usize,
        rule_eval: &RuleEval,
        row_order: &[u16],
        scratch: &mut BuildScratch,
        memusage: &AtomicI64,
    ) -> [u64; 4] {
        let w = eff_w::<W>(self.width);
        let mask_u64s = pair_mask_u64s(w);
        let t23 = self.table_for_w::<W>(row_c2, row13, rule_eval, row_order, scratch, memusage);
        // SAFETY: `t23` is valid, `w <= EXT33_MAX_WIDTH <= U8_MAX_WIDTH`, `row12 < (1 << w)`.
        let list23 = unsafe { self.bucket_entries_u8_w::<W>(t23, row12) };
        let mut out = [0u64; 4];
        for &r23 in list23 {
            let w33 = self.table_mask_for_w::<W>(
                row13,
                usize::from(r23),
                rule_eval,
                row_order,
                scratch,
                memusage,
            );
            for k in 0..mask_u64s {
                out[k] |= w33[k];
            }
        }
        out
    }

    /// Pure L1d-resident Kronecker `pair_mask(row1, row2)` for `W = 6, 7, 8` (`2–16 KiB` LUTs),
    /// computing the exact reachability bitmask in ~12–20 cycles with zero `build_table`,
    /// zero atomics, and zero `pair_masks` page faults.
    #[inline(always)]
    fn kronecker_mask_w<const W: usize>(&self, r1: usize, r2: usize) -> [u64; 4] {
        let w = eff_w::<W>(self.width);
        debug_assert!(self.half_masks_ready && (6..=U8_MAX_WIDTH).contains(&w));
        // SAFETY: `lp < low_ov_mask.len()`, `hp < high_ov_mask.len()`, and LUT indices are masked.
        unsafe {
            if w == 6 {
                let lp = ((r1 & 15) << 4) | (r2 & 15);
                let hp = ((r1 >> 2) << 4) | (r2 >> 2);
                let lm = *self.low_ov_mask.get_unchecked(lp);
                let hm = *self.high_ov_mask.get_unchecked(hp);
                let mut m0 = 0u64;
                for ov in 0..4 {
                    let rep = u64::from(*lm.get_unchecked(ov)).wrapping_mul(0x0101_0101_0101_0101);
                    m0 |= rep & *EXPAND_BYTE_MASK.get_unchecked(usize::from(*hm.get_unchecked(ov)));
                }
                [m0, 0, 0, 0]
            } else if w == 7 {
                let lp = ((r1 & 15) << 4) | (r2 & 15);
                let hp = ((r1 >> 2) << 5) | (r2 >> 2);
                let lm = *self.low_ov_mask.get_unchecked(lp);
                let hm = *self.high_ov_mask.get_unchecked(hp);
                let mut m0 = 0u64;
                let mut m1 = 0u64;
                for ov in 0..4 {
                    let rep = u64::from(*lm.get_unchecked(ov)).wrapping_mul(0x0101_0101_0101_0101);
                    let h = usize::from(*hm.get_unchecked(ov));
                    m0 |= rep & *EXPAND_BYTE_MASK.get_unchecked(h & 0xFF);
                    m1 |= rep & *EXPAND_BYTE_MASK.get_unchecked(h >> 8);
                }
                [m0, m1, 0, 0]
            } else {
                let lp = ((r1 & 31) << 5) | (r2 & 31);
                let hp = ((r1 >> 3) << 5) | (r2 >> 3);
                let lm = *self.low_ov_mask.get_unchecked(lp);
                let hm = *self.high_ov_mask.get_unchecked(hp);
                let mut m = [0u64; 4];
                for ov in 0..4 {
                    let rep = u64::from(*lm.get_unchecked(ov)).wrapping_mul(0x0001_0001_0001_0001);
                    let h = usize::from(*hm.get_unchecked(ov));
                    m[0] |= rep & *EXPAND_U16_MASK.get_unchecked(h & 0xF);
                    m[1] |= rep & *EXPAND_U16_MASK.get_unchecked((h >> 4) & 0xF);
                    m[2] |= rep & *EXPAND_U16_MASK.get_unchecked((h >> 8) & 0xF);
                    m[3] |= rep & *EXPAND_U16_MASK.get_unchecked(h >> 12);
                }
                m
            }
        }
    }

    /// Direct prebuilt `table_mask` load for `W = 6` (one word) or `W = 7` (two words),
    /// avoiding the generic `[u64; 4]` construction in the per-level setup loops.
    #[inline(always)]
    pub fn prebuilt_pair_mask_w67<const W: usize>(&self, row1: usize, row2: usize) -> [u64; 2] {
        debug_assert_eq!(self.width, W);
        debug_assert!(self.prebuilt && (W == 6 || W == 7));
        debug_assert!(row1 < (1usize << W) && row2 < (1usize << W));
        let row12 = (row1 << W) | row2;
        if W == 6 {
            // SAFETY: `row12 < (1 << 12) == pair_masks.len() / 1` and `prebuilt` is read-only.
            [unsafe { self.pair_masks.load_prebuilt_unchecked(row12) }, 0]
        } else {
            let base = row12 * 2;
            // SAFETY: `base + 1 < (1 << 14) == pair_masks.len()` and `prebuilt` is read-only.
            unsafe {
                [
                    self.pair_masks.load_prebuilt_unchecked(base),
                    self.pair_masks.load_prebuilt_unchecked(base + 1),
                ]
            }
        }
    }

    /// `const PREBUILT`-specialized mask lookup (`PREBUILT == true` eliminates all lazy/Kronecker/atomic branches).
    #[inline(always)]
    pub fn table_mask_only_p<const W: usize, const PREBUILT: bool>(
        &self,
        row1: usize,
        row2: usize,
        rule_eval: &RuleEval,
        row_order: &[u16],
        scratch: &mut BuildScratch,
        memusage: &AtomicI64,
    ) -> [u64; 4] {
        let w = eff_w::<W>(self.width);
        debug_assert_eq!(self.width, w);
        debug_assert!(w <= U8_MAX_WIDTH);
        if PREBUILT && w <= FLAT_MAX_WIDTH {
            debug_assert!(self.prebuilt && row1 < (1usize << w) && row2 < (1usize << w));
            let row12 = (row1 << w) | row2;
            if w <= EXT33_MAX_WIDTH {
                // SAFETY: `row12 < self.pair_masks_u32.len()` when `prebuilt && w <= 5`.
                return [
                    u64::from(unsafe { *self.pair_masks_u32.get_unchecked(row12) }),
                    0,
                    0,
                    0,
                ];
            }
            let mask_u64s = pair_mask_u64s(w);
            let base = row12 * mask_u64s;
            let mut out = [0u64; 4];
            for (k, slot) in out.iter_mut().enumerate().take(mask_u64s) {
                // SAFETY: `base + k < self.pair_masks.len()` and `prebuilt` guarantees no writers.
                *slot = unsafe { self.pair_masks.load_prebuilt_unchecked(base + k) };
            }
            return out;
        }
        let mask = (1usize << w) - 1;
        debug_assert!(row1 <= mask && row2 <= mask);
        let r1 = row1 & mask;
        let r2 = row2 & mask;
        if w <= EXT33_MAX_WIDTH && (PREBUILT || self.prebuilt) {
            debug_assert!(self.prebuilt);
            let row12 = (r1 << w) | r2;
            // SAFETY: `row12 < self.pair_masks_u32.len()` when `prebuilt && w <= 5`.
            return [
                u64::from(unsafe { *self.pair_masks_u32.get_unchecked(row12) }),
                0,
                0,
                0,
            ];
        }
        if w <= FLAT_MAX_WIDTH && (PREBUILT || self.prebuilt) {
            debug_assert!(self.prebuilt);
            let row12 = (r1 << w) | r2;
            let mask_u64s = pair_mask_u64s(w);
            let base = row12 * mask_u64s;
            let mut out = [0u64; 4];
            for (k, slot) in out.iter_mut().enumerate().take(mask_u64s) {
                // SAFETY: `base + k < self.pair_masks.len()` and `prebuilt` guarantees no writers.
                *slot = unsafe { self.pair_masks.load_prebuilt_unchecked(base + k) };
            }
            return out;
        }
        if (6..=U8_MAX_WIDTH).contains(&w) && self.half_masks_ready {
            return self.kronecker_mask_w::<W>(r1, r2);
        }
        self.table_mask_for_w::<W>(r1, r2, rule_eval, row_order, scratch, memusage)
    }

    #[inline(always)]
    pub fn table_for_w<const W: usize>(
        &self,
        row1: usize,
        row2: usize,
        rule_eval: &RuleEval,
        row_order: &[u16],
        scratch: &mut BuildScratch,
        memusage: &AtomicI64,
    ) -> *const u8 {
        self.table_for_p::<W, false>(row1, row2, rule_eval, row_order, scratch, memusage)
    }

    /// `const PREBUILT`-specialized table lookup (`PREBUILT == true` compiles to a single non-atomic load).
    #[inline(always)]
    pub fn table_for_p<const W: usize, const PREBUILT: bool>(
        &self,
        row1: usize,
        row2: usize,
        rule_eval: &RuleEval,
        row_order: &[u16],
        scratch: &mut BuildScratch,
        memusage: &AtomicI64,
    ) -> *const u8 {
        let w = eff_w::<W>(self.width);
        debug_assert_eq!(self.width, w);
        if PREBUILT && w <= FLAT_MAX_WIDTH {
            debug_assert!(self.prebuilt && row1 < (1usize << w) && row2 < (1usize << w));
            let row12 = (row1 << w) | row2;
            // SAFETY: `row12 < (1 << (2 * w)) == self.pair_table.len()` for valid rows and
            // `prebuilt` guarantees every entry was published before parallel search began.
            return unsafe { self.pair_table.load_prebuilt_unchecked(row12) };
        }
        let mask = (1usize << w) - 1;
        debug_assert!(row1 <= mask && row2 <= mask);
        let r1 = row1 & mask;
        let r2 = row2 & mask;
        let row12 = (r1 << w) | r2;
        if w <= FLAT_MAX_WIDTH && (PREBUILT || self.prebuilt) {
            debug_assert!(self.prebuilt);
            // SAFETY: `row12 < (1 << (2 * w)) == self.pair_table.len()` and `prebuilt` guarantees
            // all entries were written before parallel search began.
            return unsafe { self.pair_table.load_prebuilt_unchecked(row12) };
        }
        let ord = if self.single_threaded {
            Ordering::Relaxed
        } else {
            Ordering::Acquire
        };
        // SAFETY: `row12 < (1 << (2 * w)) == self.pair_table.len()`.
        let p = unsafe { self.pair_table.get_unchecked(row12) }.load(ord);
        if !p.is_null() {
            return p.cast_const();
        }
        self.build_table(r1, r2, rule_eval, row_order, scratch, memusage)
    }

    /// Zero-pointer-chase `table33` mask read for `W <= 8` (`pair_masks` + `built_bits`).
    #[inline(always)]
    pub fn table_mask_for_w<const W: usize>(
        &self,
        row1: usize,
        row2: usize,
        rule_eval: &RuleEval,
        row_order: &[u16],
        scratch: &mut BuildScratch,
        memusage: &AtomicI64,
    ) -> [u64; 4] {
        let w = eff_w::<W>(self.width);
        debug_assert_eq!(self.width, w);
        debug_assert!(w <= U8_MAX_WIDTH);
        let mask = (1usize << w) - 1;
        debug_assert!(row1 <= mask && row2 <= mask);
        let r1 = row1 & mask;
        let r2 = row2 & mask;
        let row12 = (r1 << w) | r2;
        let mask_u64s = pair_mask_u64s(w);
        let base = row12 * mask_u64s;
        if w <= FLAT_MAX_WIDTH && self.prebuilt {
            let mut out = [0u64; 4];
            for (k, slot) in out.iter_mut().enumerate().take(mask_u64s) {
                // SAFETY: `base + k < self.pair_masks.len()` and `prebuilt` guarantees no writers.
                *slot = unsafe { self.pair_masks.load_prebuilt_unchecked(base + k) };
            }
            return out;
        }
        let bit = 1u64 << (row12 & 63);
        let ord = if self.single_threaded {
            Ordering::Relaxed
        } else {
            Ordering::Acquire
        };
        // SAFETY: `row12 >> 6 < self.built_bits.len()` because `w <= U8_MAX_WIDTH` allocates
        // `(1 << (2 * w)).div_ceil(64)` words.
        if (unsafe { self.built_bits.get_unchecked(row12 >> 6) }.load(ord) & bit) == 0 {
            let _ = self.build_table(r1, r2, rule_eval, row_order, scratch, memusage);
        }
        let mut out = [0u64; 4];
        for (k, slot) in out.iter_mut().enumerate().take(mask_u64s) {
            // SAFETY: `base + k < (1 << (2 * w)) * mask_u64s == self.pair_masks.len()`.
            *slot = unsafe { self.pair_masks.get_unchecked(base + k) }.load(Ordering::Relaxed);
        }
        out
    }

    /// # Safety
    /// `ptr` must be a valid table pointer from `self`, and `r < (1 << self.width)`.
    #[inline(always)]
    pub unsafe fn has_row_w<const W: usize>(&self, ptr: *const u8, r: usize) -> bool {
        let w = eff_w::<W>(self.width);
        debug_assert_eq!(self.width, w);
        debug_assert!(r < (1usize << w));
        // SAFETY: `ptr` is 8-byte aligned and starts with `pair_mask_u64s(w)` `u64` words.
        let word = unsafe { *ptr.cast::<u64>().add(r >> 6) };
        ((word >> (r & 63)) & 1) != 0
    }

    /// 1-load per-bucket bitmask of all `row3` values in bucket `r` for `W <= 6` (O27; rank-compressed
    /// at `W = 6` to shrink all 4,096 tables from ~2.7 MiB to ~0.9 MiB).
    ///
    /// # Safety
    /// `ptr` must be a valid table pointer from `self`, `self.width <= 6`, and `r < (1 << self.width)`.
    #[inline(always)]
    pub unsafe fn bucket_mask_u64_w<const W: usize>(&self, ptr: *const u8, r: usize) -> u64 {
        let w = eff_w::<W>(self.width);
        debug_assert_eq!(self.width, w);
        debug_assert!(w <= 6);
        debug_assert!(r < (1usize << w));
        // SAFETY: `ptr` is 8-byte aligned; `W <= 5` stores flat `bkmask` at `pair_bkmask_off(w)`,
        // `W == 6` stores rank-compressed `[u64; popcnt(mask)]` at fixed offset 16.
        unsafe {
            if w <= 4 {
                let off = pair_bkmask_off(w);
                u64::from(*ptr.add(off).cast::<u16>().add(r))
            } else if w == 5 {
                let off = pair_bkmask_off(w);
                u64::from(*ptr.add(off).cast::<u32>().add(r))
            } else {
                let mask = *ptr.cast::<u64>();
                if ((mask >> r) & 1) == 0 {
                    return 0;
                }
                let rank = (mask & ((1u64 << r) - 1)).count_ones() as usize;
                *ptr.add(16).cast::<u64>().add(rank)
            }
        }
    }

    /// Branchless `W = 6` per-bucket bitmask lookup when caller already holds `mask = table_mask(ptr)`
    /// in a register and proved `((mask >> r) & 1) != 0`.
    ///
    /// # Safety
    /// `ptr` must be a valid `W = 6` table pointer from `self`, `r < 64`, and `mask` must equal
    /// `*ptr.cast::<u64>()` with bit `r` set.
    #[inline(always)]
    pub unsafe fn bucket_mask_nonempty_w6(&self, ptr: *const u8, r: usize, mask: u64) -> u64 {
        debug_assert_eq!(self.width, 6);
        debug_assert!(r < 64 && ((mask >> r) & 1) != 0);
        let rank = (mask & ((1u64 << r) - 1)).count_ones() as usize;
        // SAFETY: `ptr` is an 8-byte-aligned `W = 6` table and `rank < mask.count_ones()`.
        unsafe { *ptr.add(16).cast::<u64>().add(rank) }
    }

    /// # Safety
    /// `ptr` must be a valid table pointer from `self`, `self.width <= U8_MAX_WIDTH`, and `r < (1 << self.width)`.
    #[inline(always)]
    pub unsafe fn bucket_entries_u8_w<'a, const W: usize>(
        &self,
        ptr: *const u8,
        r: usize,
    ) -> &'a [u8] {
        let w = eff_w::<W>(self.width);
        debug_assert_eq!(self.width, w);
        debug_assert!(w <= U8_MAX_WIDTH);
        debug_assert!(r < (1usize << w));
        if w <= FLAT_MAX_WIDTH && w != 6 {
            let off_base = pair_size_off(w) + 2;
            let data_base = pair_flat_data_base(w);
            // SAFETY: Flat `u8` table (`W <= 5` and `W = 7`) stores data-relative `off[0..=N]` at `off_base`.
            unsafe {
                let start = usize::from(*ptr.add(off_base + r));
                let end = usize::from(*ptr.add(off_base + r + 1));
                let len = end - start;
                if len == 0 {
                    &[]
                } else {
                    std::slice::from_raw_parts(ptr.add(data_base + start), len)
                }
            }
        } else if w == 6 {
            // SAFETY: `ptr` is an 8-byte-aligned `W = 6` compressed table.
            unsafe {
                let mask = *ptr.cast::<u64>();
                if ((mask >> r) & 1) == 0 {
                    return &[];
                }
                let rank = (mask & ((1u64 << r) - 1)).count_ones() as usize;
                let off_base = usize::from(ptr.add(10).cast::<u16>().read());
                let data_base = usize::from(ptr.add(12).cast::<u16>().read());
                let start = usize::from(*ptr.add(off_base + rank));
                let end = usize::from(*ptr.add(off_base + rank + 1));
                std::slice::from_raw_parts(ptr.add(data_base + start), end - start)
            }
        } else {
            // Compressed `u8` (`W = 8`): fused `has_row` + `bucket_rank` in one `u64` load.
            let word_idx = r >> 6;
            // SAFETY: `ptr` is 8-byte aligned and starts with 4 `u64` mask words.
            let chunk = unsafe { *ptr.cast::<u64>().add(word_idx) };
            let bit = r & 63;
            if ((chunk >> bit) & 1) == 0 {
                return &[];
            }
            let mask_bytes = pair_mask_bytes(w);
            let size_off = pair_size_off(w);
            // SAFETY: Non-empty bucket guaranteed by mask check; `data_base: u16` at `size_off + 2`.
            unsafe {
                let pre = usize::from(*ptr.add(mask_bytes + word_idx));
                let idx = pre + (chunk & ((1u64 << bit) - 1)).count_ones() as usize;
                let data_base = usize::from(ptr.add(size_off + 2).cast::<u16>().read());
                let off_base = size_off + 4;
                let start = usize::from(*ptr.add(off_base + idx));
                let end_raw = usize::from(*ptr.add(off_base + idx + 1));
                let len = (end_raw.wrapping_sub(start).wrapping_sub(1) & 255) + 1;
                std::slice::from_raw_parts(ptr.add(data_base + start), len)
            }
        }
    }

    /// Branchless `W = 6` bucket decode when caller already holds `mask` with bit `r` set.
    ///
    /// # Safety
    /// `ptr` must be a valid `W = 6` table pointer from `self`, `r < 64`, and `mask` must equal
    /// `*ptr.cast::<u64>()` with bit `r` set.
    #[inline(always)]
    pub unsafe fn bucket_entries_u8_nonempty_w6<'a>(
        &self,
        ptr: *const u8,
        r: usize,
        mask: u64,
    ) -> &'a [u8] {
        debug_assert_eq!(self.width, 6);
        debug_assert!(r < 64 && ((mask >> r) & 1) != 0);
        let rank = (mask & ((1u64 << r) - 1)).count_ones() as usize;
        // SAFETY: Caller guarantees `ptr` is a valid `W = 6` table and bit `r` is set in `mask`.
        unsafe {
            let off_base = usize::from(ptr.add(10).cast::<u16>().read());
            let data_base = usize::from(ptr.add(12).cast::<u16>().read());
            let start = usize::from(*ptr.add(off_base + rank));
            let end = usize::from(*ptr.add(off_base + rank + 1));
            std::slice::from_raw_parts(ptr.add(data_base + start), end - start)
        }
    }

    /// Fast-path `W = 7` flat-offset bucket decode when the caller already loaded
    /// `chunk` for mask word `word_idx` and proved `((chunk >> (r & 63)) & 1) != 0`
    /// (e.g. via `mask11 & t22_mask` bit-scan).
    ///
    /// # Safety
    /// `ptr` must be a valid `W = 7` table pointer from `self`, `r < 128`, `word_idx == r >> 6`,
    /// and `chunk` must equal word `word_idx` of `ptr`'s mask with bit `r & 63` set.
    #[inline(always)]
    pub unsafe fn bucket_entries_u8_nonempty_w7<'a>(
        &self,
        ptr: *const u8,
        r: usize,
        word_idx: usize,
        chunk: u64,
    ) -> &'a [u8] {
        debug_assert_eq!(self.width, 7);
        debug_assert!(r < 128);
        let bit = r & 63;
        debug_assert_eq!(word_idx, r >> 6);
        debug_assert!(((chunk >> bit) & 1) != 0);
        let off_base = pair_size_off(7) + 2;
        let data_base = pair_flat_data_base(7);
        // SAFETY: Caller guarantees `ptr` is a valid `W = 7` table and bit `r & 63` is set in
        // mask word `word_idx`, so the bucket is non-empty and `off[r..=r + 1]` are valid.
        unsafe {
            let start = usize::from(*ptr.add(off_base + r));
            let end = usize::from(*ptr.add(off_base + r + 1));
            std::slice::from_raw_parts(ptr.add(data_base + start), end - start)
        }
    }

    /// Fast-path `W = 8` bucket decode when the caller already loaded `chunk = table_mask_u64(ptr, word_idx)`
    /// and proved `((chunk >> (r & 63)) & 1) != 0` (e.g. via `mask11 & chunk` bit-scan).
    ///
    /// # Safety
    /// `ptr` must be a valid `W = 8` table pointer from `self`, `r < 256`, `word_idx == r >> 6`,
    /// and `chunk` must equal word `word_idx` of `ptr`'s mask with bit `r & 63` set.
    #[inline(always)]
    pub unsafe fn bucket_entries_u8_nonempty_w8<'a>(
        &self,
        ptr: *const u8,
        r: usize,
        word_idx: usize,
        chunk: u64,
    ) -> &'a [u8] {
        debug_assert_eq!(self.width, 8);
        debug_assert!(r < 256);
        let bit = r & 63;
        debug_assert!(((chunk >> bit) & 1) != 0);
        let mask_bytes = pair_mask_bytes(8);
        let size_off = pair_size_off(8);
        // SAFETY: Non-empty bucket guaranteed by caller's mask check; `data_base: u16` at `size_off + 2`.
        unsafe {
            let pre = usize::from(*ptr.add(mask_bytes + word_idx));
            let idx = pre + (chunk & ((1u64 << bit) - 1)).count_ones() as usize;
            let data_base = usize::from(ptr.add(size_off + 2).cast::<u16>().read());
            let off_base = size_off + 4;
            let start = usize::from(*ptr.add(off_base + idx));
            let end_raw = usize::from(*ptr.add(off_base + idx + 1));
            let len = (end_raw.wrapping_sub(start).wrapping_sub(1) & 255) + 1;
            std::slice::from_raw_parts(ptr.add(data_base + start), len)
        }
    }

    /// # Safety
    /// `ptr` must be a valid table pointer from `self`, `self.width > U8_MAX_WIDTH`, and `r < (1 << self.width)`.
    #[inline(always)]
    pub unsafe fn bucket_entries_u16_w<'a, const W: usize>(
        &self,
        ptr: *const u8,
        r: usize,
    ) -> &'a [u16] {
        let w = eff_w::<W>(self.width);
        debug_assert_eq!(self.width, w);
        debug_assert!(w > U8_MAX_WIDTH);
        debug_assert!(r < (1usize << w));
        let word_idx = r >> 6;
        // SAFETY: `ptr` is 8-byte aligned and starts with `pair_mask_u64s(w)` `u64` words.
        let chunk = unsafe { *ptr.cast::<u64>().add(word_idx) };
        let bit = r & 63;
        if ((chunk >> bit) & 1) == 0 {
            return &[];
        }
        let mask_bytes = pair_mask_bytes(w);
        let size_off = pair_size_off(w);
        // SAFETY: Non-empty bucket guaranteed by mask check; `off[idx..=idx+1]` are `u16` offsets.
        unsafe {
            let pre = usize::from(ptr.add(mask_bytes).cast::<u16>().add(word_idx).read());
            let idx = pre + (chunk & ((1u64 << bit) - 1)).count_ones() as usize;
            let off_ptr = ptr.add(size_off + 2).cast::<u16>();
            let start = usize::from(*off_ptr.add(idx));
            let end = usize::from(*off_ptr.add(idx + 1));
            std::slice::from_raw_parts(ptr.cast::<u16>().add(start), end - start)
        }
    }

    fn alloc_bytes(
        &self,
        writer: &mut PairTableWriter,
        byte_len: usize,
        memusage: &AtomicI64,
    ) -> *mut u8 {
        let aligned_len = (byte_len + 7) & !7;
        if aligned_len > writer.chunk_left {
            let need = (4usize << self.width) + self.size_off + 64;
            let chunk_bytes = need.max(TABLE_CHUNK_MIN_BYTES);
            let bytes = (chunk_bytes + HUGE_PAGE_SIZE - 1) & !(HUGE_PAGE_SIZE - 1);
            let mapped = if self.width <= FLAT_MAX_WIDTH && writer.chunks.is_empty() {
                AlignedMmap::new_zeroed_4k(bytes)
            } else {
                AlignedMmap::new_zeroed(bytes)
            };
            if let Some(map) = mapped {
                writer.chunk_ptr = map.as_mut_ptr();
                writer.chunk_left = bytes;
                writer.chunks.push(ArenaChunk::Mmap { _map: map });
            } else {
                let u64_len = bytes / 8;
                let boxed = vec![0u64; u64_len].into_boxed_slice();
                let ptr = Box::into_raw(boxed).cast::<u64>();
                writer.chunk_ptr = ptr.cast::<u8>();
                writer.chunk_left = u64_len * 8;
                writer.chunks.push(ArenaChunk::Heap { ptr, len: u64_len });
            }
            let total_mem = memusage.fetch_add(writer.chunk_left as i64, Ordering::Relaxed)
                + writer.chunk_left as i64;
            if self.mem_limit_enabled && total_mem > self.mem_limit_bytes {
                println!("Aborting due to excessive memory usage");
                std::process::exit(1);
            }
        }
        let r = writer.chunk_ptr;
        debug_assert_eq!((r as usize) & 7, 0);
        // SAFETY: `aligned_len <= writer.chunk_left`, so advancing within the chunk is in bounds.
        unsafe {
            writer.chunk_ptr = writer.chunk_ptr.add(aligned_len);
        }
        writer.chunk_left -= aligned_len;
        r
    }

    fn grow_dedupe(&self, writer: &mut PairTableWriter, memusage: &AtomicI64) {
        let ncap = writer.dedupe_cap * 2;
        let mut nh = vec![(0u32, 0u32); ncap];
        for &(hash32, v) in &writer.dedupe {
            if v == 0 {
                continue;
            }
            let mut h = (hash32 as usize) & (ncap - 1);
            while nh[h].1 != 0 {
                h = (h + 1) & (ncap - 1);
            }
            nh[h] = (hash32, v);
        }
        let delta = ((ncap - writer.dedupe_cap) * std::mem::size_of::<(u32, u32)>()) as i64;
        memusage.fetch_add(delta, Ordering::Relaxed);
        writer.dedupe = nh;
        writer.dedupe_cap = ncap;
    }

    #[cold]
    #[inline(never)]
    pub fn build_table(
        &self,
        row1: usize,
        row2: usize,
        rule_eval: &RuleEval,
        row_order: &[u16],
        scratch: &mut BuildScratch,
        memusage: &AtomicI64,
    ) -> *const u8 {
        scratch.ensure_init();
        let w = self.width;
        let n = 1usize << w;
        let mut num_entries = 0usize;

        scratch.bucket_count[..n].fill(0);
        if w < 4 {
            rule_eval.evolve_row_batch(row1 as i32, row2 as i32, &mut scratch.partial_row4[..n]);
            for &row3_u16 in &row_order[..n] {
                let row3 = usize::from(row3_u16);
                let row4 = scratch.partial_row4[row3];
                if row4 < 0 {
                    continue;
                }
                scratch.row3_list[num_entries] = row3 as i32;
                scratch.row4_list[num_entries] = row4;
                num_entries += 1;
                scratch.bucket_count[row4 as usize] += 1;
            }
        } else {
            let lowbitcount = (w >> 1) + 1;
            let hibitcount = ((w + 1) >> 1) + 1;
            let hishift = lowbitcount - 2;
            let lowcount = 1usize << lowbitcount;
            let hicount = n >> hishift;
            let lm = lowcount - 1;
            let (low_tab, hi_tab) = scratch.partial_row4.split_at_mut(lowcount);
            if (6..=U8_MAX_WIDTH).contains(&w) && self.half_masks_ready {
                let r1l = row1 & lm;
                let r2l = row2 & lm;
                let lp = (r1l << lowbitcount) | r2l;
                let lbase = lp << lowbitcount;
                let r1h = row1 >> hishift;
                let r2h = row2 >> hishift;
                let hp = (r1h << hibitcount) | r2h;
                let hbase = hp << hibitcount;
                let row3_list = scratch.row3_list.as_mut_ptr();
                let row4_list = scratch.row4_list.as_mut_ptr();
                let bucket_count = scratch.bucket_count.as_mut_ptr();
                // SAFETY: `lbase + lowcount <= low_evolve_flat.len()`, `hbase + hicount <= high_evolve_flat.len()`,
                // `row3 < n`, `num_entries < n`, and valid `row4 < n`.
                unsafe {
                    let low_ptr = self.low_evolve_flat.as_ptr().add(lbase);
                    let hi_ptr = self.high_evolve_flat.as_ptr().add(hbase);
                    for &row3_u16 in &row_order[..n] {
                        let row3 = usize::from(row3_u16);
                        let row4 = i32::from(*low_ptr.add(row3 & lm))
                            | i32::from(*hi_ptr.add(row3 >> hishift));
                        if row4 < 0 {
                            continue;
                        }
                        *row3_list.add(num_entries) = row3 as i32;
                        *row4_list.add(num_entries) = row4;
                        num_entries += 1;
                        *bucket_count.add(row4 as usize) += 1;
                    }
                }
            } else {
                rule_eval.evolve_row_low_batch(row1 as i32, row2 as i32, lowbitcount - 1, low_tab);
                rule_eval.evolve_row_high_batch(
                    row1 as i32,
                    row2 as i32,
                    hishift,
                    hibitcount - 1,
                    &mut hi_tab[..hicount],
                );
                let row3_list = scratch.row3_list.as_mut_ptr();
                let row4_list = scratch.row4_list.as_mut_ptr();
                let bucket_count = scratch.bucket_count.as_mut_ptr();
                let low_ptr = low_tab.as_ptr();
                let hi_ptr = hi_tab.as_ptr();
                debug_assert!(row_order.len() >= n);
                debug_assert!(scratch.row3_list.len() >= n && scratch.row4_list.len() >= n);
                debug_assert!(scratch.bucket_count.len() >= n);
                for &row3_u16 in &row_order[..n] {
                    let row3 = usize::from(row3_u16);
                    // SAFETY: `row3 < n`, so `row3 & lm < lowcount`, `row3 >> hishift < hi_tab.len()`,
                    // `num_entries < n`, and `0 <= row4 < n`.
                    unsafe {
                        let row4 = *low_ptr.add(row3 & lm) | *hi_ptr.add(row3 >> hishift);
                        if row4 < 0 {
                            continue;
                        }
                        *row3_list.add(num_entries) = row3 as i32;
                        *row4_list.add(num_entries) = row4;
                        num_entries += 1;
                        *bucket_count.add(row4 as usize) += 1;
                    }
                }
            }
        }

        let tbl = &mut scratch.tbl;
        let table_bytes: usize;
        let mask_u64s = self.mask_u64s;
        let mask_bytes = self.mask_bytes;
        let size_off = self.size_off;

        if self.flat_offsets {
            if w == 6 {
                // Tier 1b: `W = 6` rank-compressed inline `bkmask[0..K]` + `off[0..=K]` + `data`
                // (~216 B/table vs ~656 B flat; shrinks all 4,096 tables from ~2.7 MiB to ~0.9 MiB).
                let mut num_buckets = 0usize;
                for &c in &scratch.bucket_count[..64] {
                    if c != 0 {
                        num_buckets += 1;
                    }
                }
                let off_base = 16 + num_buckets * 8;
                let data_base = off_base + num_buckets + 1;
                table_bytes = data_base + num_entries;
                let mut rank_of = [0u8; 64];
                if self.fast_cap > 0 {
                    let aligned_len = (table_bytes + 7) & !7;
                    let off = self.fast_off.fetch_add(aligned_len, Ordering::Relaxed);
                    if off + aligned_len <= self.fast_cap {
                        // SAFETY: `off..off + table_bytes` is a uniquely claimed, 8-byte-aligned
                        // zero-initialized range inside `self.fast_chunk`.
                        let dst = unsafe { self.fast_base.add(off) };
                        // SAFETY: `dst` has `table_bytes` writable bytes inside `self.fast_chunk`.
                        let out = unsafe { std::slice::from_raw_parts_mut(dst, table_bytes) };
                        let row12 = (row1 << 6) + row2;
                        let mut m = 0u64;
                        let mut rank = 0usize;
                        let mut rel_pos = 0usize;
                        for (r, rank_slot) in rank_of.iter_mut().enumerate() {
                            let c = scratch.bucket_count[r];
                            if c != 0 {
                                m |= 1u64 << r;
                                *rank_slot = rank as u8;
                                out[off_base + rank] = rel_pos as u8;
                                scratch.bucket_count[r] = (data_base + rel_pos) as i32;
                                rank += 1;
                                rel_pos += c as usize;
                            }
                        }
                        out[off_base + rank] = rel_pos as u8;
                        out[0..8].copy_from_slice(&m.to_ne_bytes());
                        out[8..10].copy_from_slice(&(table_bytes as u16).to_ne_bytes());
                        out[10..12].copy_from_slice(&(off_base as u16).to_ne_bytes());
                        out[12..14].copy_from_slice(&(data_base as u16).to_ne_bytes());
                        // SAFETY: `row12 < self.pair_masks.len()`.
                        unsafe { self.pair_masks.get_unchecked(row12) }.store(m, Ordering::Relaxed);
                        // SAFETY: `dst` is 8-byte aligned, `dst.add(16)` is 8-byte aligned and
                        // zero-initialized with `num_buckets` `u64` slots.
                        unsafe {
                            let bm_ptr = dst.add(16).cast::<u64>();
                            for i in 0..num_entries {
                                let r3 = scratch.row3_list[i] as usize;
                                let r4 = scratch.row4_list[i] as usize;
                                let pos = scratch.bucket_count[r4] as usize;
                                scratch.bucket_count[r4] = (pos + 1) as i32;
                                *dst.add(pos) = r3 as u8;
                                *bm_ptr.add(usize::from(rank_of[r4])) |= 1u64 << r3;
                            }
                        }
                        #[cfg(feature = "la-verify")]
                        self.verify_built_table(dst.cast_const(), row1, row2, rule_eval);
                        let pt = self.pair_table.as_slice();
                        let published = match pt[row12].compare_exchange(
                            ptr::null_mut(),
                            dst,
                            Ordering::Release,
                            Ordering::Acquire,
                        ) {
                            Ok(_) => dst,
                            Err(prev) => prev,
                        };
                        // SAFETY: `row12 >> 6 < self.built_bits.len()`.
                        unsafe { self.built_bits.get_unchecked(row12 >> 6) }
                            .fetch_or(1u64 << (row12 & 63), Ordering::Release);
                        return published.cast_const();
                    }
                }
                let mut m = 0u64;
                let mut rank = 0usize;
                let mut rel_pos = 0usize;
                for (r, rank_slot) in rank_of.iter_mut().enumerate() {
                    let c = scratch.bucket_count[r];
                    if c != 0 {
                        m |= 1u64 << r;
                        *rank_slot = rank as u8;
                        tbl[off_base + rank] = rel_pos as u8;
                        scratch.bucket_count[r] = (data_base + rel_pos) as i32;
                        rank += 1;
                        rel_pos += c as usize;
                    }
                }
                tbl[off_base + rank] = rel_pos as u8;
                tbl[0..8].copy_from_slice(&m.to_ne_bytes());
                tbl[8..10].copy_from_slice(&(table_bytes as u16).to_ne_bytes());
                tbl[10..12].copy_from_slice(&(off_base as u16).to_ne_bytes());
                tbl[12..14].copy_from_slice(&(data_base as u16).to_ne_bytes());
                tbl[14..off_base].fill(0);
                for i in 0..num_entries {
                    let r3 = scratch.row3_list[i] as usize;
                    let r4 = scratch.row4_list[i] as usize;
                    let pos = scratch.bucket_count[r4] as usize;
                    scratch.bucket_count[r4] = (pos + 1) as i32;
                    tbl[pos] = r3 as u8;
                    let byte_idx = 16 + usize::from(rank_of[r4]) * 8 + (r3 >> 3);
                    tbl[byte_idx] |= 1u8 << (r3 & 7);
                }
            } else {
                // Tier 1: `W <= 5` and `W = 7` flat `u8` (data-relative `off[0..=N]` + aligned
                // `bucket_masks[0..N]` for `W <= 5` + compile-time `data_base`, O27).
                let off_base = size_off + 2;
                let bkmask_off = pair_bkmask_off(w);
                let data_base = pair_flat_data_base(w);
                table_bytes = data_base + num_entries;
                if self.fast_cap > 0 {
                    let aligned_len = (table_bytes + 7) & !7;
                    let off = self.fast_off.fetch_add(aligned_len, Ordering::Relaxed);
                    if off + aligned_len <= self.fast_cap {
                        // SAFETY: `off..off + table_bytes` is a uniquely claimed, 8-byte-aligned range
                        // inside `self.fast_chunk`.
                        let dst = unsafe { self.fast_base.add(off) };
                        // SAFETY: `dst` has `table_bytes` writable bytes inside `self.fast_chunk`.
                        let out = unsafe { std::slice::from_raw_parts_mut(dst, table_bytes) };
                        let row12 = (row1 << w) + row2;
                        let mask_base = row12 * mask_u64s;
                        let mut rel_pos = 0usize;
                        for j in 0..mask_u64s {
                            let mut m = 0u64;
                            let lim = (n - (j << 6)).min(64);
                            let base_r = j << 6;
                            for bit in 0..lim {
                                let r = base_r + bit;
                                let c = scratch.bucket_count[r];
                                out[off_base + r] = rel_pos as u8;
                                if c != 0 {
                                    m |= 1u64 << bit;
                                    scratch.bucket_count[r] = (data_base + rel_pos) as i32;
                                    rel_pos += c as usize;
                                }
                            }
                            out[j * 8..(j + 1) * 8].copy_from_slice(&m.to_ne_bytes());
                            // SAFETY: `mask_base + j < self.pair_masks.len()`.
                            unsafe { self.pair_masks.get_unchecked(mask_base + j) }
                                .store(m, Ordering::Relaxed);
                        }
                        out[off_base + n] = rel_pos as u8;
                        out[size_off..size_off + 2]
                            .copy_from_slice(&(table_bytes as u16).to_ne_bytes());
                        // SAFETY: `dst` is 8-byte aligned, `bkmask_off` is 8-byte aligned, and `dst`
                        // came from zero-initialized `fast_chunk` mmap (no prior writes).
                        unsafe {
                            let bm_ptr = dst.add(bkmask_off);
                            for i in 0..num_entries {
                                let r3 = scratch.row3_list[i] as usize;
                                let r4 = scratch.row4_list[i] as usize;
                                let pos = scratch.bucket_count[r4] as usize;
                                scratch.bucket_count[r4] = (pos + 1) as i32;
                                *dst.add(pos) = r3 as u8;
                                if w <= 4 {
                                    *bm_ptr.cast::<u16>().add(r4) |= 1u16 << r3;
                                } else if w == 5 {
                                    *bm_ptr.cast::<u32>().add(r4) |= 1u32 << r3;
                                }
                            }
                        }
                        #[cfg(feature = "la-verify")]
                        self.verify_built_table(dst.cast_const(), row1, row2, rule_eval);
                        let pt = self.pair_table.as_slice();
                        let published = match pt[row12].compare_exchange(
                            ptr::null_mut(),
                            dst,
                            Ordering::Release,
                            Ordering::Acquire,
                        ) {
                            Ok(_) => dst,
                            Err(prev) => prev,
                        };
                        // SAFETY: `row12 >> 6 < self.built_bits.len()`.
                        unsafe { self.built_bits.get_unchecked(row12 >> 6) }
                            .fetch_or(1u64 << (row12 & 63), Ordering::Release);
                        return published.cast_const();
                    }
                }
                let mut rel_pos = 0usize;
                for j in 0..mask_u64s {
                    let mut m = 0u64;
                    let lim = (n - (j << 6)).min(64);
                    let base_r = j << 6;
                    for bit in 0..lim {
                        let r = base_r + bit;
                        let c = scratch.bucket_count[r];
                        tbl[off_base + r] = rel_pos as u8;
                        if c != 0 {
                            m |= 1u64 << bit;
                            scratch.bucket_count[r] = (data_base + rel_pos) as i32;
                            rel_pos += c as usize;
                        }
                    }
                    tbl[j * 8..(j + 1) * 8].copy_from_slice(&m.to_ne_bytes());
                }
                tbl[off_base + n] = rel_pos as u8;
                tbl[size_off..size_off + 2].copy_from_slice(&(table_bytes as u16).to_ne_bytes());
                if w <= BKMASK_MAX_WIDTH {
                    tbl[bkmask_off..data_base].fill(0);
                }
                for i in 0..num_entries {
                    let r3 = scratch.row3_list[i] as usize;
                    let r4 = scratch.row4_list[i] as usize;
                    let pos = scratch.bucket_count[r4] as usize;
                    scratch.bucket_count[r4] = (pos + 1) as i32;
                    tbl[pos] = r3 as u8;
                    if w <= BKMASK_MAX_WIDTH {
                        let elem = pair_bkmask_elem_bytes(w);
                        let byte_idx = bkmask_off + r4 * elem + (r3 >> 3);
                        tbl[byte_idx] |= 1u8 << (r3 & 7);
                    }
                }
            }
        } else if self.use_u8 {
            // Tier 2: `W = 8` compressed `u8` (data-relative `off[0..=num_buckets]`, retained `data_base: u16`).
            let mut num_buckets = 0usize;
            for &c in &scratch.bucket_count[..n] {
                if c != 0 {
                    num_buckets += 1;
                }
            }
            let off_base = size_off + 4;
            let data_base = off_base + num_buckets + 1;
            table_bytes = data_base + num_entries;
            let mut rel_pos = 0usize;
            let mut idx = 0usize;
            for j in 0..mask_u64s {
                let mut m = 0u64;
                tbl[mask_bytes + j] = idx as u8;
                let lim = (n - (j << 6)).min(64);
                let base_r = j << 6;
                for bit in 0..lim {
                    let r = base_r + bit;
                    let c = scratch.bucket_count[r];
                    if c != 0 {
                        m |= 1u64 << bit;
                        tbl[off_base + idx] = rel_pos as u8;
                        idx += 1;
                        scratch.bucket_count[r] = (data_base + rel_pos) as i32;
                        rel_pos += c as usize;
                    }
                }
                tbl[j * 8..(j + 1) * 8].copy_from_slice(&m.to_ne_bytes());
            }
            tbl[off_base + num_buckets] = rel_pos as u8;
            tbl[size_off..size_off + 2].copy_from_slice(&(table_bytes as u16).to_ne_bytes());
            tbl[size_off + 2..size_off + 4].copy_from_slice(&(data_base as u16).to_ne_bytes());
            for i in 0..num_entries {
                let r4 = scratch.row4_list[i] as usize;
                let pos = scratch.bucket_count[r4] as usize;
                scratch.bucket_count[r4] = (pos + 1) as i32;
                tbl[pos] = scratch.row3_list[i] as u8;
            }
        } else {
            // Tier 3: `W >= 9` compressed `u16` (u16-element offsets from `ptr`, no `data_base`).
            let mut num_buckets = 0usize;
            for &c in &scratch.bucket_count[..n] {
                if c != 0 {
                    num_buckets += 1;
                }
            }
            let off_base_words = (size_off + 2) >> 1;
            let data_base_words = off_base_words + num_buckets + 1;
            let total_words = data_base_words + num_entries;
            table_bytes = total_words * 2;
            let mut start_word = data_base_words;
            let mut idx = 0usize;
            for j in 0..mask_u64s {
                let mut m = 0u64;
                let pre_off = mask_bytes + j * 2;
                tbl[pre_off..pre_off + 2].copy_from_slice(&(idx as u16).to_ne_bytes());
                let lim = (n - (j << 6)).min(64);
                let base_r = j << 6;
                for bit in 0..lim {
                    let r = base_r + bit;
                    let c = scratch.bucket_count[r];
                    if c != 0 {
                        m |= 1u64 << bit;
                        let o = (off_base_words + idx) * 2;
                        tbl[o..o + 2].copy_from_slice(&(start_word as u16).to_ne_bytes());
                        idx += 1;
                        scratch.bucket_count[r] = start_word as i32;
                        start_word += c as usize;
                    }
                }
                tbl[j * 8..(j + 1) * 8].copy_from_slice(&m.to_ne_bytes());
            }
            let end_o = (off_base_words + num_buckets) * 2;
            tbl[end_o..end_o + 2].copy_from_slice(&(start_word as u16).to_ne_bytes());
            tbl[size_off..size_off + 2].copy_from_slice(&(table_bytes as u16).to_ne_bytes());
            for i in 0..num_entries {
                let r4 = scratch.row4_list[i] as usize;
                let pos = scratch.bucket_count[r4] as usize;
                scratch.bucket_count[r4] = (pos + 1) as i32;
                let byte_pos = pos * 2;
                tbl[byte_pos..byte_pos + 2]
                    .copy_from_slice(&(scratch.row3_list[i] as u16).to_ne_bytes());
            }
        }

        let built = &tbl[..table_bytes];
        let row12 = (row1 << w) + row2;
        let hash32 = qfind_pure_rs::port::qfind_hash_table_bytes(built);

        let mut writer = self.writer.lock().expect("pairTable mutex poisoned");
        let pt = self.pair_table.as_slice();
        let existing = pt[row12].load(Ordering::Acquire);
        if !existing.is_null() {
            return existing.cast_const();
        }
        if writer.dedupe_cap == 0 {
            writer.dedupe_cap = 1024;
            writer.dedupe = vec![(0u32, 0u32); 1024];
        }
        let mut h = (hash32 as usize) & (writer.dedupe_cap - 1);
        let result: *mut u8;
        loop {
            let (entry_hash, v) = writer.dedupe[h];
            if v == 0 {
                let dst = self.alloc_bytes(&mut writer, table_bytes, memusage);
                // SAFETY: `dst` has `table_bytes` writable bytes inside a newly allocated arena
                // slice disjoint from `built`.
                unsafe {
                    ptr::copy_nonoverlapping(built.as_ptr(), dst, table_bytes);
                }
                result = dst;
                writer.dedupe[h] = (hash32, (row12 + 1) as u32);
                writer.dedupe_count += 1;
                if writer.dedupe_count * 2 > writer.dedupe_cap {
                    self.grow_dedupe(&mut writer, memusage);
                }
                break;
            }
            if entry_hash == hash32 {
                let other = pt[(v - 1) as usize].load(Ordering::Relaxed);
                // SAFETY: `other` was previously published into `pt` from `self`'s immutable arena.
                let other_slice = unsafe { self.table_bytes(other.cast_const()) };
                if other_slice.len() == table_bytes && other_slice == built {
                    result = other;
                    break;
                }
            }
            h = (h + 1) & (writer.dedupe_cap - 1);
        }
        #[cfg(feature = "la-verify")]
        self.verify_built_table(result.cast_const(), row1, row2, rule_eval);
        if self.use_u8 {
            let base = row12 * mask_u64s;
            for k in 0..mask_u64s {
                let mut bytes = [0u8; 8];
                bytes.copy_from_slice(&built[k * 8..(k + 1) * 8]);
                // SAFETY: `base + k < self.pair_masks.len()`.
                unsafe { self.pair_masks.get_unchecked(base + k) }
                    .store(u64::from_ne_bytes(bytes), Ordering::Relaxed);
            }
            pt[row12].store(result, Ordering::Release);
            // SAFETY: `row12 >> 6 < self.built_bits.len()`.
            unsafe { self.built_bits.get_unchecked(row12 >> 6) }
                .fetch_or(1u64 << (row12 & 63), Ordering::Release);
        } else {
            pt[row12].store(result, Ordering::Release);
        }
        result.cast_const()
    }

    #[cfg(feature = "la-verify")]
    #[cold]
    fn verify_built_table(&self, ptr: *const u8, row1: usize, row2: usize, rule_eval: &RuleEval) {
        let w = self.width;
        let n = 1usize << w;
        let mut expected_masks = vec![0u64; self.mask_u64s];
        let mut expected_bk = if w <= BKMASK_MAX_WIDTH {
            vec![0u64; n]
        } else {
            Vec::new()
        };
        let mut expected_counts = vec![0usize; n];
        for r3 in 0..n {
            let r4 = rule_eval.evolve_row(row1 as i32, row2 as i32, r3 as i32);
            if r4 >= 0 {
                let r4u = r4 as usize;
                expected_masks[r4u >> 6] |= 1u64 << (r4u & 63);
                expected_counts[r4u] += 1;
                if w <= BKMASK_MAX_WIDTH {
                    expected_bk[r4u] |= 1u64 << r3;
                }
            }
        }
        if self.half_masks_ready && (6..=U8_MAX_WIDTH).contains(&w) {
            let km = self.kronecker_mask_w::<0>(row1, row2);
            for (k, &exp_m) in expected_masks.iter().enumerate() {
                assert_eq!(
                    km[k], exp_m,
                    "la-verify PairTables kronecker mask mismatch w={w} r1={row1} r2={row2} word={k}"
                );
            }
        }
        // SAFETY: `ptr` was just built by `self.build_table` for `(row1, row2)`.
        unsafe {
            for (k, &exp_m) in expected_masks.iter().enumerate() {
                assert_eq!(
                    self.table_mask_u64(ptr, k),
                    exp_m,
                    "la-verify PairTables header mask mismatch w={w} r1={row1} r2={row2} word={k}"
                );
            }
            for r4 in 0..n {
                let entries = self.bucket_entries(ptr, r4);
                assert_eq!(
                    entries.len(),
                    expected_counts[r4],
                    "la-verify PairTables bucket len mismatch w={w} r1={row1} r2={row2} r4={r4}"
                );
                assert_eq!(self.has_row(ptr, r4), expected_counts[r4] != 0);
                let mut seen_bk = 0u64;
                match entries {
                    PairEntries::U8(s) => {
                        for &r3 in s {
                            assert_eq!(
                                rule_eval.evolve_row(row1 as i32, row2 as i32, i32::from(r3)),
                                r4 as i32,
                                "la-verify PairTables entry mismatch w={w} r1={row1} r2={row2} r3={r3} r4={r4}"
                            );
                            if w <= BKMASK_MAX_WIDTH {
                                seen_bk |= 1u64 << r3;
                            }
                        }
                    }
                    PairEntries::U16(s) => {
                        for &r3 in s {
                            assert_eq!(
                                rule_eval.evolve_row(row1 as i32, row2 as i32, i32::from(r3)),
                                r4 as i32,
                                "la-verify PairTables entry mismatch w={w} r1={row1} r2={row2} r3={r3} r4={r4}"
                            );
                        }
                    }
                }
                if w <= BKMASK_MAX_WIDTH {
                    let got_bk = self.bucket_mask_u64_w::<0>(ptr, r4);
                    assert_eq!(
                        got_bk, expected_bk[r4],
                        "la-verify PairTables bucket_mask mismatch w={w} r1={row1} r2={row2} r4={r4}"
                    );
                    assert_eq!(seen_bk, got_bk);
                    if w == 6 && expected_counts[r4] != 0 {
                        assert_eq!(
                            self.bucket_mask_nonempty_w6(ptr, r4, expected_masks[0]),
                            expected_bk[r4]
                        );
                        assert_eq!(
                            self.bucket_entries_u8_nonempty_w6(ptr, r4, expected_masks[0]),
                            self.bucket_entries_u8_w::<6>(ptr, r4)
                        );
                    }
                } else if w == 7 && self.half_masks_ready {
                    let mut exp_bk0 = 0u64;
                    let mut exp_bk1 = 0u64;
                    if let PairEntries::U8(s) = entries {
                        for &r3 in s {
                            if (r3 & 64) == 0 {
                                exp_bk0 |= 1u64 << r3;
                            } else {
                                exp_bk1 |= 1u64 << (r3 & 63);
                            }
                        }
                    }
                    let got_bk = self.kronecker_bkmask_w7(row1, row2, r4);
                    assert_eq!(
                        got_bk,
                        (exp_bk0, exp_bk1),
                        "la-verify PairTables kronecker_bkmask_w7 mismatch r1={row1} r2={row2} r4={r4}"
                    );
                    if expected_counts[r4] != 0 {
                        let k = r4 >> 6;
                        assert_eq!(
                            self.bucket_entries_u8_nonempty_w7(ptr, r4, k, expected_masks[k]),
                            self.bucket_entries_u8_w::<7>(ptr, r4),
                            "la-verify PairTables bucket_entries_u8_nonempty_w7 mismatch r1={row1} r2={row2} r4={r4}"
                        );
                    }
                } else if w == U8_MAX_WIDTH && self.half_masks_ready {
                    let mut exp_bk = [0u64; 4];
                    if let PairEntries::U8(s) = entries {
                        for &r3 in s {
                            let r = usize::from(r3);
                            exp_bk[r >> 6] |= 1u64 << (r & 63);
                        }
                    }
                    let got_bk = self.kronecker_bkmask_w8(row1, row2, r4);
                    assert_eq!(
                        got_bk, exp_bk,
                        "la-verify PairTables kronecker_bkmask_w8 mismatch r1={row1} r2={row2} r4={r4}"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
#[inline]
pub fn hash_table_words(words: &[u16]) -> u32 {
    let byte_len = std::mem::size_of_val(words);
    // SAFETY: `words` is a valid slice of `u16` (no padding); reading its raw bytes is safe.
    let p = unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), byte_len) };
    qfind_pure_rs::port::qfind_hash_table_bytes(p)
}

/// Branchless wrap-decode of a `u8` factored half-table group length (`1..=256`).
///
/// Precondition: the caller MUST have already verified the group is non-empty (`mask != 0`).
#[inline(always)]
pub fn fac_wrap_len(start: u8, end: u8) -> usize {
    usize::from(end.wrapping_sub(start).wrapping_sub(1)) + 1
}

pub struct FactoredTables {
    #[cfg(feature = "la-verify")]
    pub width: usize,
    pub low_half_bits: usize,
    pub low_result_bits: usize,
    pub high_half_shift: usize,
    pub high_half_bits: usize,
    pub high_result_bits: usize,
    pub low_offsets_per_pair: usize,
    pub high_offsets_per_pair: usize,
    pub low_half_rows: AlignedBuf<u8>,
    pub high_half_rows: AlignedBuf<u8>,
    pub low_half_offsets: AlignedBuf<u8>,
    pub high_half_offsets: AlignedBuf<u8>,
    pub low_half_masks: AlignedBuf<u8>,
    pub high_half_masks: AlignedBuf<u8>,
    pub low_half_ov_masks: AlignedBuf<[u64; 4]>,
    pub high_half_ov_masks: AlignedBuf<[u64; 4]>,
    pub low_half_ov_masks16: AlignedBuf<u64>,
    pub high_half_ov_masks16: AlignedBuf<u64>,
    pub low_half_r22_bits16: AlignedBuf<u16>,
    pub high_half_r22_bits16: AlignedBuf<u16>,
    pub low_half_r22_bits: AlignedBuf<u32>,
    pub high_half_r22_bits: AlignedBuf<u32>,
    pub low_half_r22_bits64: AlignedBuf<u64>,
    pub high_half_r22_bits64: AlignedBuf<u64>,
}

impl FactoredTables {
    pub fn build(
        width: usize,
        num_threads: usize,
        rule_eval: &RuleEval,
        memusage: &AtomicI64,
    ) -> Self {
        let low_half_bits = (width >> 1) + 1;
        let low_result_bits = low_half_bits - 1;
        let high_half_shift = low_half_bits - 2;
        let high_half_bits = width - high_half_shift;
        let high_result_bits = width - low_result_bits;
        let low_offsets_per_pair = (4usize << low_result_bits) + 1;
        let high_offsets_per_pair = (4usize << high_result_bits) + 1;

        let (
            low_half_rows,
            low_half_offsets,
            low_half_masks,
            low_half_ov_masks,
            low_half_ov_masks16,
            low_half_r22_bits16,
            low_half_r22_bits,
            low_half_r22_bits64,
        ) = Self::build_half_table(
            false,
            low_half_bits,
            low_result_bits,
            low_result_bits,
            high_half_shift,
            high_result_bits,
            num_threads,
            rule_eval,
            memusage,
        );
        let (
            high_half_rows,
            high_half_offsets,
            high_half_masks,
            high_half_ov_masks,
            high_half_ov_masks16,
            high_half_r22_bits16,
            high_half_r22_bits,
            high_half_r22_bits64,
        ) = Self::build_half_table(
            true,
            high_half_bits,
            high_result_bits,
            low_result_bits,
            high_half_shift,
            high_result_bits,
            num_threads,
            rule_eval,
            memusage,
        );

        let fac = Self {
            #[cfg(feature = "la-verify")]
            width,
            low_half_bits,
            low_result_bits,
            high_half_shift,
            high_half_bits,
            high_result_bits,
            low_offsets_per_pair,
            high_offsets_per_pair,
            low_half_rows,
            high_half_rows,
            low_half_offsets,
            high_half_offsets,
            low_half_masks,
            high_half_masks,
            low_half_ov_masks,
            high_half_ov_masks,
            low_half_ov_masks16,
            high_half_ov_masks16,
            low_half_r22_bits16,
            high_half_r22_bits16,
            low_half_r22_bits,
            high_half_r22_bits,
            low_half_r22_bits64,
            high_half_r22_bits64,
        };
        #[cfg(feature = "la-verify")]
        fac.verify_tables(rule_eval);
        fac
    }

    #[cfg(feature = "la-verify")]
    #[cold]
    fn verify_tables(&self, rule_eval: &RuleEval) {
        // 1. Cross-check derived bit-parallel `ov_masks` and `r22_bits{,64}` against primary
        //    `half_rows`/`half_offsets`/`half_masks` for every half-pair.
        let low_pairs = 1usize << (2 * self.low_half_bits);
        let low_res_cnt = 1usize << self.low_result_bits;
        let low_res_mask = low_res_cnt - 1;
        if self.low_result_bits <= 6 {
            for p in 0..low_pairs {
                let mut exp_ov = [0u64; 4];
                for r4 in 0..low_res_cnt {
                    let m = self.low_half_masks[(p << self.low_result_bits) | r4];
                    for (ov, exp_ov_slot) in exp_ov.iter_mut().enumerate() {
                        if ((m >> ov) & 1) != 0 {
                            *exp_ov_slot |= 1u64 << r4;
                            let o_idx = p * self.low_offsets_per_pair + (r4 << 2) + ov;
                            let s_u8 = self.low_half_offsets[o_idx];
                            let e_u8 = self.low_half_offsets[o_idx + 1];
                            let s = usize::from(s_u8);
                            let len = fac_wrap_len(s_u8, e_u8);
                            let mut exp_r22 = 0u64;
                            for i in s..(s + len) {
                                let r3 =
                                    usize::from(self.low_half_rows[(p << self.low_half_bits) + i]);
                                exp_r22 |= 1u64 << (r3 & low_res_mask);
                            }
                            // SAFETY: `self.low_result_bits <= 6` and indices are in bounds.
                            let got_r22 = unsafe { self.low_r22_bits_w::<0>(p, r4, ov) };
                            assert_eq!(
                                got_r22, exp_r22,
                                "la-verify FactoredTables low_r22_bits mismatch w={} p={p} r4={r4} ov={ov}",
                                self.width
                            );
                        }
                    }
                }
                assert_eq!(
                    self.low_half_ov_masks[p], exp_ov,
                    "la-verify FactoredTables low_ov_masks mismatch w={} p={p}",
                    self.width
                );
                if self.low_result_bits <= 4 {
                    let exp_pk =
                        exp_ov[0] | (exp_ov[1] << 16) | (exp_ov[2] << 32) | (exp_ov[3] << 48);
                    assert_eq!(
                        self.low_half_ov_masks16[p], exp_pk,
                        "la-verify FactoredTables low_ov_masks16 mismatch w={} p={p}",
                        self.width
                    );
                }
            }
        }
        let high_pairs = 1usize << (2 * self.high_half_bits);
        let high_res_cnt = 1usize << self.high_result_bits;
        if self.high_result_bits <= 6 {
            for p in 0..high_pairs {
                let mut exp_ov = [0u64; 4];
                for r4 in 0..high_res_cnt {
                    let m = self.high_half_masks[(p << self.high_result_bits) | r4];
                    for (ov, exp_ov_slot) in exp_ov.iter_mut().enumerate() {
                        if ((m >> ov) & 1) != 0 {
                            *exp_ov_slot |= 1u64 << r4;
                            let o_idx = p * self.high_offsets_per_pair + (r4 << 2) + ov;
                            let s_u8 = self.high_half_offsets[o_idx];
                            let e_u8 = self.high_half_offsets[o_idx + 1];
                            let s = usize::from(s_u8);
                            let len = fac_wrap_len(s_u8, e_u8);
                            let mut exp_r22 = 0u64;
                            for i in s..(s + len) {
                                let r3 = usize::from(
                                    self.high_half_rows[(p << self.high_half_bits) + i],
                                );
                                exp_r22 |= 1u64 << (r3 >> 1);
                            }
                            // SAFETY: `self.high_result_bits <= 6` and indices are in bounds.
                            let got_r22 = unsafe { self.high_r22_bits_w::<0>(p, r4, ov) };
                            assert_eq!(
                                got_r22, exp_r22,
                                "la-verify FactoredTables high_r22_bits mismatch w={} p={p} r4={r4} ov={ov}",
                                self.width
                            );
                        }
                    }
                }
                assert_eq!(
                    self.high_half_ov_masks[p], exp_ov,
                    "la-verify FactoredTables high_ov_masks mismatch w={} p={p}",
                    self.width
                );
                if self.high_result_bits <= 4 {
                    let exp_pk =
                        exp_ov[0] | (exp_ov[1] << 16) | (exp_ov[2] << 32) | (exp_ov[3] << 48);
                    assert_eq!(
                        self.high_half_ov_masks16[p], exp_pk,
                        "la-verify FactoredTables high_ov_masks16 mismatch w={} p={p}",
                        self.width
                    );
                }
            }
        }

        // 2. Cross-check full-row `fac.rows` / `fac.has_row` against ground-truth `RuleEval::evolve_row`
        //    on a deterministic set of `(row1, row2)` pairs covering boundary and pseudorandom rows.
        let n = 1usize << self.width;
        let sample_pairs = if self.width <= 7 { 64 } else { 32 };
        let mut buf = vec![0u16; n];
        let mut expected_rows: Vec<Vec<u16>> = vec![Vec::new(); n];
        for idx in 0..sample_pairs {
            let (r1, r2) = match idx {
                0 => (0, 0),
                1 => (n - 1, n - 1),
                2 => (0, n - 1),
                3 => (n - 1, 0),
                _ => {
                    let h = (idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                    (
                        ((h >> 16) as usize) & (n - 1),
                        ((h >> 36) as usize) & (n - 1),
                    )
                }
            };
            for v in &mut expected_rows {
                v.clear();
            }
            for r3 in 0..n {
                let r4 = rule_eval.evolve_row(r1 as i32, r2 as i32, r3 as i32);
                if r4 >= 0 {
                    expected_rows[r4 as usize].push(r3 as u16);
                }
            }
            let tref = self.table_ref(r1, r2);
            for (r4, exp) in expected_rows.iter().enumerate() {
                assert_eq!(
                    self.has_row(tref, r4),
                    !exp.is_empty(),
                    "la-verify FactoredTables has_row mismatch w={} r1={r1} r2={r2} r4={r4}",
                    self.width
                );
                let got = self.rows(tref, r4, &mut buf);
                assert_eq!(
                    got.len(),
                    exp.len(),
                    "la-verify FactoredTables rows len mismatch w={} r1={r1} r2={r2} r4={r4}",
                    self.width
                );
                let mut got_sorted = got.to_vec();
                got_sorted.sort_unstable();
                assert_eq!(
                    got_sorted, *exp,
                    "la-verify FactoredTables rows content mismatch w={} r1={r1} r2={r2} r4={r4}",
                    self.width
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn build_half_table(
        is_high: bool,
        half_bits: usize,
        result_bits: usize,
        low_result_bits: usize,
        high_half_shift: usize,
        high_result_bits: usize,
        num_threads: usize,
        rule_eval: &RuleEval,
        memusage: &AtomicI64,
    ) -> (
        AlignedBuf<u8>,
        AlignedBuf<u8>,
        AlignedBuf<u8>,
        AlignedBuf<[u64; 4]>,
        AlignedBuf<u64>,
        AlignedBuf<u16>,
        AlignedBuf<u32>,
        AlignedBuf<u64>,
    ) {
        let num_pairs = 1usize << (2 * half_bits);
        let offsets_per_pair = (4usize << result_bits) + 1;
        let mut rows_out = AlignedBuf::new_zeroed(num_pairs << half_bits);
        let mut offsets_out = AlignedBuf::new_zeroed(num_pairs * offsets_per_pair);
        let mut masks_out = AlignedBuf::new_zeroed(num_pairs << result_bits);
        let build_ov_masks = result_bits <= 6;
        let build_ov_masks16 = result_bits <= 4;
        let mut ov_masks_out =
            AlignedBuf::<[u64; 4]>::new_zeroed(if build_ov_masks { num_pairs } else { 0 });
        let mut ov_masks16_out =
            AlignedBuf::<u64>::new_zeroed(if build_ov_masks16 { num_pairs } else { 0 });
        let build_r22_bits16 = result_bits <= 4;
        let build_r22_bits = result_bits == 5;
        let build_r22_bits64 = result_bits == 6;
        let r22_buckets_per_pair = 4usize << result_bits;
        let mut r22_bits16_out = AlignedBuf::<u16>::new_zeroed(if build_r22_bits16 {
            num_pairs * r22_buckets_per_pair
        } else {
            0
        });
        let mut r22_bits_out = AlignedBuf::<u32>::new_zeroed(if build_r22_bits {
            num_pairs * r22_buckets_per_pair
        } else {
            0
        });
        let mut r22_bits64_out = AlignedBuf::<u64>::new_zeroed(if build_r22_bits64 {
            num_pairs * r22_buckets_per_pair
        } else {
            0
        });
        let low_res_mask = (1usize << low_result_bits) - 1;

        let added = ((num_pairs << half_bits)
            + num_pairs * offsets_per_pair
            + (num_pairs << result_bits)) as i64;
        memusage.fetch_add(added, Ordering::Relaxed);

        let half_count = 1usize << half_bits;
        let half_mask = half_count - 1;

        let fill_chunk = |pair_start: usize,
                          rows_chunk: &mut [u8],
                          offs_chunk: &mut [u8],
                          masks_chunk: &mut [u8],
                          ov_chunk: &mut [[u64; 4]],
                          ov16_chunk: &mut [u64],
                          r22_16_chunk: &mut [u16],
                          r22_chunk: &mut [u32],
                          r22_64_chunk: &mut [u64]| {
            let chunk_pairs = rows_chunk.len() >> half_bits;
            let mut result = vec![0i32; half_count];
            let mut group_count = vec![0usize; 4usize << result_bits];

            for local_pair in 0..chunk_pairs {
                let pair = pair_start + local_pair;
                let r1 = (pair >> half_bits) as i32;
                let r2 = (pair & half_mask) as i32;
                group_count.fill(0);
                if !is_high {
                    rule_eval.evolve_row_low_batch(r1, r2, low_result_bits, &mut result);
                    for (r3, &r4) in result.iter().enumerate() {
                        if r4 >= 0 {
                            let ov = r3 >> high_half_shift;
                            group_count[((r4 as usize) << 2) | ov] += 1;
                        }
                    }
                } else {
                    rule_eval.evolve_row_high_batch(
                        r1 << high_half_shift,
                        r2 << high_half_shift,
                        high_half_shift,
                        high_result_bits,
                        &mut result,
                    );
                    for (r3, res_slot) in result.iter_mut().enumerate() {
                        let v = *res_slot;
                        if v >= 0 {
                            let r4 = v >> low_result_bits;
                            *res_slot = r4;
                            let ov = r3 & 3;
                            group_count[((r4 as usize) << 2) | ov] += 1;
                        }
                    }
                }

                let pair_offs = &mut offs_chunk
                    [local_pair * offsets_per_pair..(local_pair + 1) * offsets_per_pair];
                let mut pos = 0usize;
                for k in 0..(4usize << result_bits) {
                    pair_offs[k] = pos as u8;
                    let start = pos;
                    pos += group_count[k];
                    group_count[k] = start;
                }
                pair_offs[4usize << result_bits] = pos as u8;

                let pair_rows =
                    &mut rows_chunk[local_pair << half_bits..(local_pair + 1) << half_bits];
                let pair_masks =
                    &mut masks_chunk[local_pair << result_bits..(local_pair + 1) << result_bits];
                let r22_base = local_pair * r22_buckets_per_pair;
                let mut ov_acc = [0u64; 4];
                if build_ov_masks {
                    for (r3, &r4) in result.iter().enumerate() {
                        if r4 < 0 {
                            continue;
                        }
                        let r4u = r4 as usize;
                        let ov = if is_high {
                            r3 & 3
                        } else {
                            r3 >> high_half_shift
                        };
                        let gi = (r4u << 2) | ov;
                        let wp = group_count[gi];
                        group_count[gi] += 1;
                        pair_rows[wp] = r3 as u8;
                        pair_masks[r4u] |= 1u8 << ov;
                        ov_acc[ov] |= 1u64 << r4u;
                        let r3_res = if is_high { r3 >> 1 } else { r3 & low_res_mask };
                        if build_r22_bits16 {
                            r22_16_chunk[r22_base + gi] |= 1u16 << r3_res;
                        } else if build_r22_bits {
                            r22_chunk[r22_base + gi] |= 1u32 << r3_res;
                        } else if build_r22_bits64 {
                            r22_64_chunk[r22_base + gi] |= 1u64 << r3_res;
                        }
                    }
                    ov_chunk[local_pair] = ov_acc;
                    if build_ov_masks16 {
                        ov16_chunk[local_pair] =
                            ov_acc[0] | (ov_acc[1] << 16) | (ov_acc[2] << 32) | (ov_acc[3] << 48);
                    }
                } else {
                    for (r3, &r4) in result.iter().enumerate() {
                        if r4 < 0 {
                            continue;
                        }
                        let r4u = r4 as usize;
                        let ov = if is_high {
                            r3 & 3
                        } else {
                            r3 >> high_half_shift
                        };
                        let gi = (r4u << 2) | ov;
                        let wp = group_count[gi];
                        group_count[gi] += 1;
                        pair_rows[wp] = r3 as u8;
                        pair_masks[r4u] |= 1u8 << ov;
                    }
                }
            }
        };

        let workers = num_threads.max(1);
        if workers > 1 && (num_pairs << half_bits) >= 65_536 {
            let pairs_per_chunk = num_pairs.div_ceil(workers);
            let rows_s: &mut [u8] = &mut rows_out;
            let offs_s: &mut [u8] = &mut offsets_out;
            let masks_s: &mut [u8] = &mut masks_out;
            let ov_s: &mut [[u64; 4]] = &mut ov_masks_out;
            let ov16_s: &mut [u64] = &mut ov_masks16_out;
            let r22_16_s: &mut [u16] = &mut r22_bits16_out;
            let r22_s: &mut [u32] = &mut r22_bits_out;
            let r22_64_s: &mut [u64] = &mut r22_bits64_out;
            std::thread::scope(|s| {
                let mut rows_it = rows_s.chunks_mut(pairs_per_chunk << half_bits);
                let mut offs_it = offs_s.chunks_mut(pairs_per_chunk * offsets_per_pair);
                let mut masks_it = masks_s.chunks_mut(pairs_per_chunk << result_bits);
                let mut ov_rem = ov_s;
                let mut ov16_rem = ov16_s;
                let mut r22_16_rem = r22_16_s;
                let mut r22_rem = r22_s;
                let mut r22_64_rem = r22_64_s;
                let mut pair_start = 0usize;
                while let (Some(rc), Some(oc), Some(mc)) =
                    (rows_it.next(), offs_it.next(), masks_it.next())
                {
                    let cp = rc.len() >> half_bits;
                    let (ovc, ov_rest) = if build_ov_masks {
                        ov_rem.split_at_mut(cp)
                    } else {
                        (&mut [][..], ov_rem)
                    };
                    ov_rem = ov_rest;
                    let (ov16c, ov16_rest) = if build_ov_masks16 {
                        ov16_rem.split_at_mut(cp)
                    } else {
                        (&mut [][..], ov16_rem)
                    };
                    ov16_rem = ov16_rest;
                    let (r22_16c, r22_16_rest) = if build_r22_bits16 {
                        r22_16_rem.split_at_mut(cp * r22_buckets_per_pair)
                    } else {
                        (&mut [][..], r22_16_rem)
                    };
                    r22_16_rem = r22_16_rest;
                    let (r22c, r22_rest) = if build_r22_bits {
                        r22_rem.split_at_mut(cp * r22_buckets_per_pair)
                    } else {
                        (&mut [][..], r22_rem)
                    };
                    r22_rem = r22_rest;
                    let (r22_64c, r22_64_rest) = if build_r22_bits64 {
                        r22_64_rem.split_at_mut(cp * r22_buckets_per_pair)
                    } else {
                        (&mut [][..], r22_64_rem)
                    };
                    r22_64_rem = r22_64_rest;
                    let ps = pair_start;
                    pair_start += cp;
                    s.spawn(move || fill_chunk(ps, rc, oc, mc, ovc, ov16c, r22_16c, r22c, r22_64c));
                }
            });
        } else {
            fill_chunk(
                0,
                &mut rows_out,
                &mut offsets_out,
                &mut masks_out,
                &mut ov_masks_out,
                &mut ov_masks16_out,
                &mut r22_bits16_out,
                &mut r22_bits_out,
                &mut r22_bits64_out,
            );
        }
        (
            rows_out,
            offsets_out,
            masks_out,
            ov_masks_out,
            ov_masks16_out,
            r22_bits16_out,
            r22_bits_out,
            r22_bits64_out,
        )
    }

    #[inline(always)]
    pub fn table_ref(&self, row1: usize, row2: usize) -> u32 {
        self.table_ref_w::<0>(row1, row2)
    }

    #[inline(always)]
    pub fn has_row(&self, t_ref: u32, row4: usize) -> bool {
        self.m22_w::<0>(t_ref, row4) != 0
    }

    #[inline(always)]
    pub fn rows<'a>(&self, t_ref: u32, row4: usize, buf: &'a mut [u16]) -> &'a [u16] {
        self.rows_w::<0>(t_ref, row4, buf)
    }
}

/// Precomputed `(table23, row12, row13)` descriptor hoisted out of the `row11` loop in factored
/// cone lookahead (O5, O13, O20), with lazy transposed `ml_bits`/`mh_bits` (`[u64; 4]` per `u`).
#[derive(Clone, Copy)]
pub struct FactoredInner23 {
    m23: u8,
    ml_ready: u8,
    mh_ready: u8,
    p23l_base: usize,
    p23h_base: usize,
    l13_shift: usize,
    h13_shift: usize,
    o23l: [u8; 5],
    o23h: [u8; 5],
    ml_bits: [std::mem::MaybeUninit<[u64; 4]>; 4],
    mh_bits: [std::mem::MaybeUninit<[u64; 4]>; 4],
}

impl FactoredInner23 {
    /// Allocate an empty descriptor on the stack without zeroing the 256 B `ml_bits`/`mh_bits` arrays.
    #[inline(always)]
    pub fn new_empty() -> Self {
        Self {
            m23: 0,
            ml_ready: 0,
            mh_ready: 0,
            p23l_base: 0,
            p23h_base: 0,
            l13_shift: 0,
            h13_shift: 0,
            o23l: [0; 5],
            o23h: [0; 5],
            ml_bits: [std::mem::MaybeUninit::uninit(); 4],
            mh_bits: [std::mem::MaybeUninit::uninit(); 4],
        }
    }
}

impl FactoredTables {
    #[inline(always)]
    pub fn table_ref_w<const W: usize>(&self, row1: usize, row2: usize) -> u32 {
        let lb = if W != 0 {
            fac_low_half_bits(W)
        } else {
            self.low_half_bits
        };
        let hb = if W != 0 {
            fac_high_half_bits(W)
        } else {
            self.high_half_bits
        };
        let hs = if W != 0 {
            fac_high_half_shift(W)
        } else {
            self.high_half_shift
        };
        let low_mask = (1usize << lb) - 1;
        let low_pair = (((row1 & low_mask) << lb) | (row2 & low_mask)) as u32;
        let high_pair = (((row1 >> hs) << hb) | (row2 >> hs)) as u32;
        low_pair | (high_pair << 16)
    }

    #[inline(always)]
    pub fn m22_w<const W: usize>(&self, t_ref: u32, row4: usize) -> u8 {
        let lr = if W != 0 {
            fac_low_result_bits(W)
        } else {
            self.low_result_bits
        };
        let hr = if W != 0 {
            fac_high_result_bits(W)
        } else {
            self.high_result_bits
        };
        let rm = (1usize << lr) - 1;
        let low_pair = (t_ref & 0xFFFF) as usize;
        let high_pair = (t_ref >> 16) as usize;
        let li = (low_pair << lr) | (row4 & rm);
        let hi = (high_pair << hr) | (row4 >> lr);
        debug_assert!(li < self.low_half_masks.len() && hi < self.high_half_masks.len());
        // SAFETY: `li` and `hi` are bounded by the half-mask table sizes for width `W`.
        unsafe { *self.low_half_masks.get_unchecked(li) & *self.high_half_masks.get_unchecked(hi) }
    }

    #[inline(always)]
    pub fn rows_w<'a, const W: usize>(
        &self,
        t_ref: u32,
        row4: usize,
        buf: &'a mut [u16],
    ) -> &'a [u16] {
        let lb = if W != 0 {
            fac_low_half_bits(W)
        } else {
            self.low_half_bits
        };
        let hb = if W != 0 {
            fac_high_half_bits(W)
        } else {
            self.high_half_bits
        };
        let hs = if W != 0 {
            fac_high_half_shift(W)
        } else {
            self.high_half_shift
        };
        let lr = if W != 0 {
            fac_low_result_bits(W)
        } else {
            self.low_result_bits
        };
        let hr = if W != 0 {
            fac_high_result_bits(W)
        } else {
            self.high_result_bits
        };
        let low_opp = if W != 0 {
            fac_low_offsets_per_pair(W)
        } else {
            self.low_offsets_per_pair
        };
        let high_opp = if W != 0 {
            fac_high_offsets_per_pair(W)
        } else {
            self.high_offsets_per_pair
        };
        let rm = (1usize << lr) - 1;

        let low_pair = (t_ref & 0xFFFF) as usize;
        let high_pair = (t_ref >> 16) as usize;
        let row4_low = row4 & rm;
        let row4_high = row4 >> lr;
        let li = (low_pair << lr) | row4_low;
        let hi = (high_pair << hr) | row4_high;
        debug_assert!(li < self.low_half_masks.len() && hi < self.high_half_masks.len());
        // SAFETY: `li` and `hi` are bounded by the allocated half-mask table sizes.
        let mut overlap_mask = unsafe {
            *self.low_half_masks.get_unchecked(li) & *self.high_half_masks.get_unchecked(hi)
        };
        let mut count = 0usize;
        if overlap_mask != 0 {
            let lo_base = low_pair * low_opp + (row4_low << 2);
            let hi_base = high_pair * high_opp + (row4_high << 2);
            let low_rows_base = low_pair << lb;
            let high_rows_base = high_pair << hb;
            while overlap_mask != 0 {
                let ov = overlap_mask.trailing_zeros() as usize;
                overlap_mask &= overlap_mask - 1;
                // SAFETY: `lo_base + ov + 1 < low_half_offsets.len()`, `hi_base + ov + 1 < high_half_offsets.len()`,
                // and `ov` is a set bit of `overlap_mask` so both groups are guaranteed non-empty.
                let (l_slice, h_slice) = unsafe {
                    let ls_u8 = *self.low_half_offsets.get_unchecked(lo_base + ov);
                    let le_u8 = *self.low_half_offsets.get_unchecked(lo_base + ov + 1);
                    let hs_u8 = *self.high_half_offsets.get_unchecked(hi_base + ov);
                    let he_u8 = *self.high_half_offsets.get_unchecked(hi_base + ov + 1);
                    let ls = usize::from(ls_u8);
                    let l_len = fac_wrap_len(ls_u8, le_u8);
                    let hs_i = usize::from(hs_u8);
                    let h_len = fac_wrap_len(hs_u8, he_u8);
                    (
                        self.low_half_rows
                            .get_unchecked(low_rows_base + ls..low_rows_base + ls + l_len),
                        self.high_half_rows
                            .get_unchecked(high_rows_base + hs_i..high_rows_base + hs_i + h_len),
                    )
                };
                for &lr_b in l_slice {
                    let lr16 = u16::from(lr_b);
                    for &hr_b in h_slice {
                        debug_assert!(count < buf.len());
                        // SAFETY: Total valid predecessors for `row4` never exceeds `1 << W <= buf.len()`.
                        unsafe {
                            *buf.get_unchecked_mut(count) = lr16 | (u16::from(hr_b) << hs);
                        }
                        count += 1;
                    }
                }
            }
        }
        &buf[..count]
    }

    /// Decode the predecessor rows for `(t_ref, row4)` directly into `out`, avoiding the
    /// intermediate scratch-slice copy used by `rows_w` in level setup.
    #[inline(always)]
    pub fn decode_rows_into_w<const W: usize>(
        &self,
        t_ref: u32,
        row4: usize,
        out: &mut Vec<u16>,
        cap: usize,
    ) -> usize {
        let lb = if W != 0 {
            fac_low_half_bits(W)
        } else {
            self.low_half_bits
        };
        let hb = if W != 0 {
            fac_high_half_bits(W)
        } else {
            self.high_half_bits
        };
        let hs = if W != 0 {
            fac_high_half_shift(W)
        } else {
            self.high_half_shift
        };
        let lr = if W != 0 {
            fac_low_result_bits(W)
        } else {
            self.low_result_bits
        };
        let hr = if W != 0 {
            fac_high_result_bits(W)
        } else {
            self.high_result_bits
        };
        let low_opp = if W != 0 {
            fac_low_offsets_per_pair(W)
        } else {
            self.low_offsets_per_pair
        };
        let high_opp = if W != 0 {
            fac_high_offsets_per_pair(W)
        } else {
            self.high_offsets_per_pair
        };
        let rm = (1usize << lr) - 1;
        let low_pair = (t_ref & 0xFFFF) as usize;
        let high_pair = (t_ref >> 16) as usize;
        let row4_low = row4 & rm;
        let row4_high = row4 >> lr;
        let li = (low_pair << lr) | row4_low;
        let hi = (high_pair << hr) | row4_high;
        out.clear();
        debug_assert!(li < self.low_half_masks.len() && hi < self.high_half_masks.len());
        // SAFETY: `li` and `hi` are bounded by the allocated half-mask table sizes.
        let mut overlap_mask = unsafe {
            *self.low_half_masks.get_unchecked(li) & *self.high_half_masks.get_unchecked(hi)
        };
        if overlap_mask == 0 {
            return 0;
        }
        if out.capacity() < cap {
            out.reserve(cap);
        }
        let dst = out.as_mut_ptr();
        let mut count = 0usize;
        let lo_base = low_pair * low_opp + (row4_low << 2);
        let hi_base = high_pair * high_opp + (row4_high << 2);
        let low_rows_base = low_pair << lb;
        let high_rows_base = high_pair << hb;
        while overlap_mask != 0 {
            let ov = overlap_mask.trailing_zeros() as usize;
            overlap_mask &= overlap_mask - 1;
            // SAFETY: `lo_base + ov + 1`/`hi_base + ov + 1` are valid offset entries for a set
            // bit of `overlap_mask`; wrapped group lengths stay inside the pair's row bucket.
            let (l_slice, h_slice) = unsafe {
                let ls_u8 = *self.low_half_offsets.get_unchecked(lo_base + ov);
                let le_u8 = *self.low_half_offsets.get_unchecked(lo_base + ov + 1);
                let hs_u8 = *self.high_half_offsets.get_unchecked(hi_base + ov);
                let he_u8 = *self.high_half_offsets.get_unchecked(hi_base + ov + 1);
                let ls = usize::from(ls_u8);
                let l_len = fac_wrap_len(ls_u8, le_u8);
                let hs_i = usize::from(hs_u8);
                let h_len = fac_wrap_len(hs_u8, he_u8);
                (
                    self.low_half_rows
                        .get_unchecked(low_rows_base + ls..low_rows_base + ls + l_len),
                    self.high_half_rows
                        .get_unchecked(high_rows_base + hs_i..high_rows_base + hs_i + h_len),
                )
            };
            for &lr_b in l_slice {
                let lr16 = u16::from(lr_b);
                for &hr_b in h_slice {
                    debug_assert!(count < cap);
                    // SAFETY: `count < cap <= out.capacity()` and this writes `count + 1` entries.
                    unsafe {
                        *dst.add(count) = lr16 | (u16::from(hr_b) << hs);
                    }
                    count += 1;
                }
            }
        }
        // SAFETY: `0..count` entries were initialized above and `count <= cap <= out.capacity()`.
        unsafe { out.set_len(count) };
        count
    }

    #[inline(always)]
    pub fn prepare_inner_23_into_w<const W: usize>(
        &self,
        ref23: u32,
        row12: usize,
        row13: usize,
        out: &mut FactoredInner23,
    ) -> bool {
        let lb = if W != 0 {
            fac_low_half_bits(W)
        } else {
            self.low_half_bits
        };
        let hb = if W != 0 {
            fac_high_half_bits(W)
        } else {
            self.high_half_bits
        };
        let hs = if W != 0 {
            fac_high_half_shift(W)
        } else {
            self.high_half_shift
        };
        let lr = if W != 0 {
            fac_low_result_bits(W)
        } else {
            self.low_result_bits
        };
        let hr = if W != 0 {
            fac_high_result_bits(W)
        } else {
            self.high_result_bits
        };
        let low_opp = if W != 0 {
            fac_low_offsets_per_pair(W)
        } else {
            self.low_offsets_per_pair
        };
        let high_opp = if W != 0 {
            fac_high_offsets_per_pair(W)
        } else {
            self.high_offsets_per_pair
        };
        let rm = (1usize << lr) - 1;

        let p23l = (ref23 & 0xFFFF) as usize;
        let p23h = (ref23 >> 16) as usize;
        let r12l = row12 & rm;
        let r12h = row12 >> lr;

        let low_masks = self.low_half_masks.as_ptr();
        let high_masks = self.high_half_masks.as_ptr();
        let low_offs = self.low_half_offsets.as_ptr();
        let high_offs = self.high_half_offsets.as_ptr();

        // SAFETY: All pair and result indices are masked/shifted to their exact half-table widths
        // allocated in `build_half_table`, and each result bucket has 5 offset entries (`0..=4`).
        unsafe {
            let m23 = *low_masks.add((p23l << lr) | r12l) & *high_masks.add((p23h << hr) | r12h);
            if m23 == 0 {
                return false;
            }
            let o23l_ptr = low_offs.add(p23l * low_opp + (r12l << 2));
            let o23h_ptr = high_offs.add(p23h * high_opp + (r12h << 2));
            out.m23 = m23;
            out.ml_ready = 0;
            out.mh_ready = 0;
            out.p23l_base = p23l << lb;
            out.p23h_base = p23h << hb;
            out.l13_shift = (row13 & ((1usize << lb) - 1)) << lb;
            out.h13_shift = (row13 >> hs) << hb;
            out.o23l = [
                *o23l_ptr,
                *o23l_ptr.add(1),
                *o23l_ptr.add(2),
                *o23l_ptr.add(3),
                *o23l_ptr.add(4),
            ];
            out.o23h = [
                *o23h_ptr,
                *o23h_ptr.add(1),
                *o23h_ptr.add(2),
                *o23h_ptr.add(3),
                *o23h_ptr.add(4),
            ];
            true
        }
    }

    /// Load the precomputed `r22` result-bit mask for `(low_pair, r_low, ov)` (`lr <= 6`).
    ///
    /// # Safety
    /// Caller must ensure `low_result_bits <= 6` and `((low_pair << lr) | r_low) << 2 | ov`
    /// is within the half-table bounds.
    #[inline(always)]
    pub unsafe fn low_r22_bits_w<const W: usize>(
        &self,
        low_pair: usize,
        r_low: usize,
        ov: usize,
    ) -> u64 {
        let lr = if W != 0 {
            fac_low_result_bits(W)
        } else {
            self.low_result_bits
        };
        let idx = (((low_pair << lr) | r_low) << 2) | ov;
        if lr <= 4 {
            // SAFETY: Caller guarantees `idx` is within `low_half_r22_bits16`.
            u64::from(unsafe { *self.low_half_r22_bits16.as_ptr().add(idx) })
        } else if lr == 5 {
            // SAFETY: Caller guarantees `idx` is within `low_half_r22_bits`.
            u64::from(unsafe { *self.low_half_r22_bits.as_ptr().add(idx) })
        } else {
            debug_assert_eq!(lr, 6);
            // SAFETY: Caller guarantees `idx` is within `low_half_r22_bits64`.
            unsafe { *self.low_half_r22_bits64.as_ptr().add(idx) }
        }
    }

    /// Load the precomputed `r22` result-bit mask for `(high_pair, r_high, ov)` (`hr <= 6`).
    ///
    /// # Safety
    /// Caller must ensure `high_result_bits <= 6` and `((high_pair << hr) | r_high) << 2 | ov`
    /// is within the half-table bounds.
    #[inline(always)]
    pub unsafe fn high_r22_bits_w<const W: usize>(
        &self,
        high_pair: usize,
        r_high: usize,
        ov: usize,
    ) -> u64 {
        let hr = if W != 0 {
            fac_high_result_bits(W)
        } else {
            self.high_result_bits
        };
        let idx = (((high_pair << hr) | r_high) << 2) | ov;
        if hr <= 4 {
            // SAFETY: Caller guarantees `idx` is within `high_half_r22_bits16`.
            u64::from(unsafe { *self.high_half_r22_bits16.as_ptr().add(idx) })
        } else if hr == 5 {
            // SAFETY: Caller guarantees `idx` is within `high_half_r22_bits`.
            u64::from(unsafe { *self.high_half_r22_bits.as_ptr().add(idx) })
        } else {
            debug_assert_eq!(hr, 6);
            // SAFETY: Caller guarantees `idx` is within `high_half_r22_bits64`.
            unsafe { *self.high_half_r22_bits64.as_ptr().add(idx) }
        }
    }

    #[inline(always)]
    pub fn factored_inner_with_23_m22_w<const W: usize>(
        &self,
        ref22: u32,
        row11: usize,
        m22: u8,
        desc: &mut FactoredInner23,
    ) -> bool {
        debug_assert!(m22 != 0);
        let lb = if W != 0 {
            fac_low_half_bits(W)
        } else {
            self.low_half_bits
        };
        let hb = if W != 0 {
            fac_high_half_bits(W)
        } else {
            self.high_half_bits
        };
        let lr = if W != 0 {
            fac_low_result_bits(W)
        } else {
            self.low_result_bits
        };
        let hr = if W != 0 {
            fac_high_result_bits(W)
        } else {
            self.high_result_bits
        };
        let low_opp = if W != 0 {
            fac_low_offsets_per_pair(W)
        } else {
            self.low_offsets_per_pair
        };
        let high_opp = if W != 0 {
            fac_high_offsets_per_pair(W)
        } else {
            self.high_offsets_per_pair
        };
        let rm = (1usize << lr) - 1;

        let p22l = (ref22 & 0xFFFF) as usize;
        let p22h = (ref22 >> 16) as usize;
        let r11l = row11 & rm;
        let r11h = row11 >> lr;

        let low_offs = self.low_half_offsets.as_ptr();
        let high_offs = self.high_half_offsets.as_ptr();
        let low_rows = self.low_half_rows.as_ptr();
        let high_rows = self.high_half_rows.as_ptr();

        // SAFETY: All pair, offset, row, and mask indices are bounded by `build_half_table`'s
        // allocations; `u` and `v` are set bit indices in `0..4` guaranteeing non-empty groups.
        unsafe {
            let o22l = low_offs.add(p22l * low_opp + (r11l << 2));
            let o22h = high_offs.add(p22h * high_opp + (r11h << 2));
            let e22l = low_rows.add(p22l << lb);
            let e22h = high_rows.add(p22h << hb);

            if lr <= 6 && hr <= 6 {
                let low_ov = self.low_half_ov_masks.as_ptr();
                let high_ov = self.high_half_ov_masks.as_ptr();
                let mut r22_l_bits = [0u64; 4];
                let mut mv0 = m22;
                while mv0 != 0 {
                    let v = mv0.trailing_zeros() as usize;
                    mv0 &= mv0 - 1;
                    *r22_l_bits.get_unchecked_mut(v) = self.low_r22_bits_w::<W>(p22l, r11l, v);
                }

                let mut mu = desc.m23;
                while mu != 0 {
                    let u = mu.trailing_zeros() as usize;
                    mu &= mu - 1;
                    if (desc.ml_ready & (1u8 << u)) == 0 {
                        let e23l = low_rows.add(desc.p23l_base);
                        let s23l_u8 = *desc.o23l.get_unchecked(u);
                        let t23l_u8 = *desc.o23l.get_unchecked(u + 1);
                        let s23l = usize::from(s23l_u8);
                        let len_l = fac_wrap_len(s23l_u8, t23l_u8);
                        let mut acc = *low_ov.add(desc.l13_shift | usize::from(*e23l.add(s23l)));
                        for i23 in (s23l + 1)..(s23l + len_l) {
                            let m = *low_ov.add(desc.l13_shift | usize::from(*e23l.add(i23)));
                            acc[0] |= m[0];
                            acc[1] |= m[1];
                            acc[2] |= m[2];
                            acc[3] |= m[3];
                        }
                        desc.ml_bits.get_unchecked_mut(u).write(acc);
                        desc.ml_ready |= 1u8 << u;
                    }
                    let ml = desc.ml_bits.get_unchecked(u).assume_init_ref();

                    let mut mv = m22;
                    while mv != 0 {
                        let v = mv.trailing_zeros() as usize;
                        mv &= mv - 1;
                        let b_l = *r22_l_bits.get_unchecked(v);
                        let mut a_l = u8::from((b_l & ml[0]) != 0)
                            | (u8::from((b_l & ml[1]) != 0) << 1)
                            | (u8::from((b_l & ml[2]) != 0) << 2)
                            | (u8::from((b_l & ml[3]) != 0) << 3);
                        if a_l == 0 {
                            continue;
                        }

                        if (desc.mh_ready & (1u8 << u)) == 0 {
                            let e23h = high_rows.add(desc.p23h_base);
                            let s23h_u8 = *desc.o23h.get_unchecked(u);
                            let t23h_u8 = *desc.o23h.get_unchecked(u + 1);
                            let s23h = usize::from(s23h_u8);
                            let len_h = fac_wrap_len(s23h_u8, t23h_u8);
                            let mut acc =
                                *high_ov.add(desc.h13_shift | usize::from(*e23h.add(s23h)));
                            for i23 in (s23h + 1)..(s23h + len_h) {
                                let m = *high_ov.add(desc.h13_shift | usize::from(*e23h.add(i23)));
                                acc[0] |= m[0];
                                acc[1] |= m[1];
                                acc[2] |= m[2];
                                acc[3] |= m[3];
                            }
                            desc.mh_bits.get_unchecked_mut(u).write(acc);
                            desc.mh_ready |= 1u8 << u;
                        }
                        let b_h = self.high_r22_bits_w::<W>(p22h, r11h, v);
                        let mh = desc.mh_bits.get_unchecked(u).assume_init_ref();
                        while a_l != 0 {
                            let ov33 = a_l.trailing_zeros() as usize;
                            a_l &= a_l - 1;
                            if (b_h & *mh.get_unchecked(ov33)) != 0 {
                                return true;
                            }
                        }
                    }
                }
                return false;
            }

            // Fallback for `W > 12` (where `lr > 6 || hr > 6`).
            let high_masks = self.high_half_masks.as_ptr();
            let low_masks = self.low_half_masks.as_ptr();
            let e23l = low_rows.add(desc.p23l_base);
            let e23h = high_rows.add(desc.p23h_base);
            let mut mu = desc.m23;
            while mu != 0 {
                let u = mu.trailing_zeros() as usize;
                mu &= mu - 1;
                let s23l_u8 = *desc.o23l.get_unchecked(u);
                let t23l_u8 = *desc.o23l.get_unchecked(u + 1);
                let s23l = usize::from(s23l_u8);
                let t23l = s23l + fac_wrap_len(s23l_u8, t23l_u8);
                let s23h_u8 = *desc.o23h.get_unchecked(u);
                let t23h_u8 = *desc.o23h.get_unchecked(u + 1);
                let s23h = usize::from(s23h_u8);
                let t23h = s23h + fac_wrap_len(s23h_u8, t23h_u8);

                let mut mv = m22;
                while mv != 0 {
                    let v = mv.trailing_zeros() as usize;
                    mv &= mv - 1;
                    let s22l_u8 = *o22l.add(v);
                    let t22l_u8 = *o22l.add(v + 1);
                    let s22l = usize::from(s22l_u8);
                    let t22l = s22l + fac_wrap_len(s22l_u8, t22l_u8);
                    let mut a_l = 0u8;
                    for i23 in s23l..t23l {
                        let r23 = usize::from(*e23l.add(i23));
                        let mk = low_masks.add((desc.l13_shift | r23) << lr);
                        for i22 in s22l..t22l {
                            a_l |= *mk.add(usize::from(*e22l.add(i22)) & rm);
                        }
                    }
                    if a_l == 0 {
                        continue;
                    }
                    let s22h_u8 = *o22h.add(v);
                    let t22h_u8 = *o22h.add(v + 1);
                    let s22h = usize::from(s22h_u8);
                    let t22h = s22h + fac_wrap_len(s22h_u8, t22h_u8);
                    let mut a_h = 0u8;
                    for i23 in s23h..t23h {
                        let r23 = usize::from(*e23h.add(i23));
                        let mk = high_masks.add((desc.h13_shift | r23) << hr);
                        for i22 in s22h..t22h {
                            a_h |= *mk.add(usize::from(*e22h.add(i22)) >> 1);
                        }
                    }
                    if (a_l & a_h) != 0 {
                        return true;
                    }
                }
            }
        }
        false
    }

    #[inline(always)]
    pub fn factored_inner_with_23_w<const W: usize>(
        &self,
        ref22: u32,
        row11: usize,
        desc: &mut FactoredInner23,
    ) -> bool {
        let m22 = self.m22_w::<W>(ref22, row11);
        if m22 == 0 {
            return false;
        }
        self.factored_inner_with_23_m22_w::<W>(ref22, row11, m22, desc)
    }
}

pub struct Tables {
    pub width: usize,
    pub decode_cap: usize,
    pub hdr_words: usize,
    pub use_factored: bool,
    pub rule_eval: RuleEval,
    pub flip_row: Vec<u16>,
    pub causes_birth: Vec<u8>,
    pub row_order: Vec<u16>,
    pub pair: Option<PairTables>,
    pub factored: Option<FactoredTables>,
}

impl Tables {
    /// Borrow the factored tables without re-checking the `Option` discriminant.
    ///
    /// Callers must only invoke this on factored-table paths (`use_factored` / split lookahead),
    /// which always build `factored` in `Tables::build`.
    #[inline(always)]
    pub fn factored_ref(&self) -> &FactoredTables {
        debug_assert!(self.factored.is_some());
        // SAFETY: `factored` is `Some` on every factored/split table configuration.
        unsafe { self.factored.as_ref().unwrap_unchecked() }
    }

    pub fn build(
        width: usize,
        params: &[i32],
        rule_eval: RuleEval,
        use_factored: bool,
        use_split_lookahead: i32,
        mem_limit_bytes: i64,
        memusage: &AtomicI64,
    ) -> Self {
        let n = 1usize << width;
        let decode_cap = n + 8;
        let hdr_words = pair_hdr_words(width);

        let flip_row = make_flip(width);
        let mut causes_birth = vec![0u8; n];
        for (j, slot) in causes_birth.iter_mut().enumerate() {
            *slot = u8::from(rule_eval.evolve_row(j as i32, 0, 0) != 0);
        }

        let mut row_order_weight = vec![0u32; n];
        if params[P_REORDER] == 1 {
            rule_eval.gen_stat_counts(&mut row_order_weight);
        } else if params[P_REORDER] == 2 {
            for i in 1..n {
                row_order_weight[i] = 1 + row_order_weight[i & (i - 1)];
            }
        }
        row_order_weight[0] = u32::MAX;
        let mut row_order: Vec<u16> = (0..n).map(|i| (n - 1 - i) as u16).collect();
        if params[P_REORDER] != 0 {
            sort_rows(&mut row_order, &row_order_weight);
        }

        let pair = if !use_factored {
            let mut pt = PairTables::new(width, params[P_MEMLIMIT], mem_limit_bytes, memusage);
            pt.set_single_threaded(params[P_NUMTHREADS] <= 1);
            pt.init_half_masks(&rule_eval);
            if width <= FLAT_MAX_WIDTH {
                pt.prebuild_all(&rule_eval, &row_order, memusage);
            }
            Some(pt)
        } else {
            None
        };

        let factored = if use_factored || use_split_lookahead != 0 {
            let num_threads = (params[P_NUMTHREADS].max(1)) as usize;
            Some(FactoredTables::build(
                width,
                num_threads,
                &rule_eval,
                memusage,
            ))
        } else {
            None
        };

        if let Some(ref pt) = pair
            && width > FLAT_MAX_WIDTH
        {
            let mut scratch = BuildScratch::new(width, hdr_words);
            pt.build_table(0, 0, &rule_eval, &row_order, &mut scratch, memusage);
        }

        Self {
            width,
            decode_cap,
            hdr_words,
            use_factored,
            rule_eval,
            flip_row,
            causes_birth,
            row_order,
            pair,
            factored,
        }
    }

    #[cfg(feature = "la-verify")]
    #[inline(always)]
    pub fn fill_successors(
        &self,
        row1: usize,
        row2: usize,
        row3: usize,
        buf: &mut [u16],
        scratch: &mut BuildScratch,
        memusage: &AtomicI64,
    ) -> usize {
        if self.use_factored {
            let fac = self.factored.as_ref().expect("factored tables built");
            let t = fac.table_ref(row1, row2);
            fac.rows(t, row3, buf).len()
        } else {
            let pt = self.pair.as_ref().expect("pair tables built");
            let t = pt.table_for(
                row1,
                row2,
                &self.rule_eval,
                &self.row_order,
                scratch,
                memusage,
            );
            // SAFETY: `t` came from `pt.table_for` and `row3 < (1 << self.width)`.
            let entries = unsafe { pt.bucket_entries(t, row3) };
            entries.copy_into_u16(buf)
        }
    }

    /// Zero-copy check returning `(nonempty, cache_id)` for `(row1, row2, row3)` without decoding
    /// successor rows into a scratch buffer (used by the fast `-c` lookahead cache).
    #[inline(always)]
    pub fn successor_id_and_nonempty(
        &self,
        row1: usize,
        row2: usize,
        row3: usize,
        scratch: &mut BuildScratch,
        memusage: &AtomicI64,
    ) -> (bool, u64) {
        if self.use_factored {
            let fac = self.factored.as_ref().expect("factored tables built");
            let t = fac.table_ref(row1, row2);
            let id = ((u64::from(t) << 16) | (row3 as u64)) + 1;
            (fac.has_row(t, row3), id)
        } else {
            let pt = self.pair.as_ref().expect("pair tables built");
            let ptr = pt.table_for(
                row1,
                row2,
                &self.rule_eval,
                &self.row_order,
                scratch,
                memusage,
            );
            // SAFETY: `ptr` came from `pt.table_for` and `row3 < (1 << self.width)`.
            let (start, len) = unsafe { pt.bucket_find(ptr, row3) };
            let id = ((ptr as usize as u64) << 16) | (start as u64);
            (len != 0, id)
        }
    }

    #[cfg(feature = "la-verify")]
    #[inline(always)]
    pub fn fill_successors_with_id(
        &self,
        row1: usize,
        row2: usize,
        row3: usize,
        buf: &mut [u16],
        scratch: &mut BuildScratch,
        memusage: &AtomicI64,
    ) -> (usize, u64) {
        if self.use_factored {
            let fac = self.factored.as_ref().expect("factored tables built");
            let t = fac.table_ref(row1, row2);
            let id = ((u64::from(t) << 16) | (row3 as u64)) + 1;
            let len = fac.rows(t, row3, buf).len();
            (len, id)
        } else {
            let pt = self.pair.as_ref().expect("pair tables built");
            let ptr = pt.table_for(
                row1,
                row2,
                &self.rule_eval,
                &self.row_order,
                scratch,
                memusage,
            );
            // SAFETY: `ptr` came from `pt.table_for` and `row3 < (1 << self.width)`.
            let (start, len) = unsafe { pt.bucket_find(ptr, row3) };
            let id = ((ptr as usize as u64) << 16) | (start as u64);
            if len != 0 {
                // SAFETY: `ptr` came from `pt.table_for` and `row3 < (1 << self.width)`.
                let entries = unsafe { pt.bucket_entries(ptr, row3) };
                entries.copy_into_u16(buf);
            }
            (len, id)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::units::qfind_pure::qfind::params::{SYM_EVEN, SYM_UNDEF};
    use crate::units::qfind_pure::qfind::rule::parse_rule;

    #[test]
    fn test_pair_tables_u8_tiers_and_w8_256_wrap() {
        // Verify W=7 flat u8 (prebuilt) and W=8 compressed u8 against direct rule evaluation.
        let mut rule_table = [0i32; 512];
        parse_rule("B3/S23", &mut rule_table).unwrap();

        for w in [6usize, 7usize, 8usize] {
            let n = 1usize << w;
            let eval = RuleEval::new(&rule_table, w, SYM_EVEN, SYM_UNDEF, 0);
            let row_order: Vec<u16> = (0..n as u16).collect();
            let mem = AtomicI64::new(0);
            let mut pt = PairTables::new(w, -1, 0, &mem);
            pt.init_half_masks(&eval);
            if w <= FLAT_MAX_WIDTH {
                pt.prebuild_all(&eval, &row_order, &mem);
            }
            let mut scratch = BuildScratch::new(w, pair_hdr_words(w));
            for &(r1, r2) in &[(0usize, 0usize), (1, 3), (5, 7), (n - 1, 0)] {
                let ptr = pt.table_for(r1, r2, &eval, &row_order, &mut scratch, &mem);
                assert_eq!((ptr as usize) & 7, 0, "8-byte alignment required");
                for r4 in 0..n {
                    let mut expected = Vec::new();
                    for r3 in 0..n {
                        if eval.evolve_row(r1 as i32, r2 as i32, r3 as i32) == r4 as i32 {
                            expected.push(r3 as u8);
                        }
                    }
                    // SAFETY: `ptr` came from `pt.table_for` and `r4 < (1 << w)`.
                    let got: &[u8] = unsafe {
                        if w == 6 {
                            pt.bucket_entries_u8_w::<6>(ptr, r4)
                        } else if w == 7 {
                            pt.bucket_entries_u8_w::<7>(ptr, r4)
                        } else {
                            pt.bucket_entries_u8_w::<8>(ptr, r4)
                        }
                    };
                    assert_eq!(got, expected.as_slice(), "w={w} r1={r1} r2={r2} r4={r4}");
                    // SAFETY: `ptr` came from `pt.table_for` and `r4 < (1 << w)`.
                    assert_eq!(unsafe { pt.has_row(ptr, r4) }, !expected.is_empty());
                    if w == 6 {
                        let exp_bk: u64 = expected.iter().fold(0u64, |acc, &r3| acc | (1u64 << r3));
                        // SAFETY: `ptr` is valid `W = 6` table and `r4 < 64`.
                        assert_eq!(unsafe { pt.bucket_mask_u64_w::<6>(ptr, r4) }, exp_bk);
                    } else if w == 8 {
                        let mut exp_bk = [0u64; 4];
                        for &r3 in &expected {
                            let r = usize::from(r3);
                            exp_bk[r >> 6] |= 1u64 << (r & 63);
                        }
                        assert_eq!(
                            pt.kronecker_bkmask_w8(r1, r2, r4),
                            exp_bk,
                            "kronecker_bkmask_w8 r1={r1} r2={r2} r4={r4}"
                        );
                    }
                }
            }
        }

        // Verify W=8 256-entry single-bucket wrap-decode (all 256 rows map to r4=0 in B/S rule).
        let mut dead_rule = [0i32; 512];
        parse_rule("B/S", &mut dead_rule).unwrap();
        let eval_dead = RuleEval::new(&dead_rule, 8, SYM_EVEN, SYM_UNDEF, 0);
        let row_order: Vec<u16> = (0..256u16).collect();
        let mem = AtomicI64::new(0);
        let pt = PairTables::new(8, -1, 0, &mem);
        let mut scratch = BuildScratch::new(8, pair_hdr_words(8));
        let ptr = pt.table_for(0, 0, &eval_dead, &row_order, &mut scratch, &mem);
        // SAFETY: `ptr` came from `pt.table_for` and `0, 1, 255 < 256`.
        unsafe {
            let b0 = pt.bucket_entries_u8_w::<8>(ptr, 0);
            assert_eq!(
                b0.len(),
                256,
                "W=8 full 256-entry bucket must wrap-decode to 256"
            );
            assert!(pt.bucket_entries_u8_w::<8>(ptr, 1).is_empty());
            assert!(pt.bucket_entries_u8_w::<8>(ptr, 255).is_empty());
        }
    }

    #[test]
    fn test_factored_u8_wrap_decode_boundary() {
        assert_eq!(fac_wrap_len(0, 1), 1);
        assert_eq!(fac_wrap_len(0, 255), 255);
        assert_eq!(fac_wrap_len(0, 0), 256);
        assert_eq!(fac_wrap_len(10, 10), 256);
        assert_eq!(fac_wrap_len(250, 4), 10);
        assert_eq!(fac_wrap_len(255, 0), 1);
    }
}
