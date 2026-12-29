# qfind-rs Wave 5 Performance Optimizations (O29–O33)

* **Status:** Active Implementation Plan (Self-Reviewed)
* **Date:** 2026-12-16
* **Goal:** Bring Rust speed over `current/qfind -DINNER_SPLIT` to **>= +70–90% faster** (`<= 0.588x`, targeting `<= 0.526x` / `<= 0.50x` wall-time ratio) across **every** priority class `(a)`, `(b)`, `(c)`, `(d)` (plus `--long` and `--fair`), while strictly preserving exhaustive parity (`la-verify`, `341/341` replay, `667/667` pure-kernel gate), bidirectional `.dmp` compatibility, `< 10 GiB` peak RSS, `#![forbid(unsafe_code)]` in `rust/qfind-pure-rs`, `// SAFETY:` on all `unsafe` in `rust/app`, and single-binary portability across `x86_64` Linux, `aarch64` Linux, and Apple Silicon macOS.

---

## Baseline (3-Round Interleaved vs `gcc -O3 -mcpu=native -fopenmp -DINNER_SPLIT`)

* **Group (a) (`< c/6`, `w = 10–12`):** `0.636x` (`-36.4%`, `+57.2%` faster)
* **Group (b) (`>= c/6`, `w = 5–8`):** `0.752x` (`-24.8%`, `+33.0%` faster) — dragged by 4 micro-cases (`3–12 ms`) and `W = 7` scalar `l22` loop
* **Group (c) (`< c/6`, `w = 4–7`):** `0.594x` (`-40.6%`, `+68.4%` faster) — dragged by `c_c7_w7_even_t4` (`-27.2%`) and repeated `i12` scanning
* **Group (d) (`>= c/6`, `w = 10–12`):** `0.530x` (`-47.0%`, `+88.7%` faster)

---

## Algorithmic & Architectural Tracks

### Track O29 — Split Lookahead Breakthroughs (`lookahead.rs`, `tables.rs`)
1. **Key `SplitCache` and `L0SplitTable` on `r11 = res(u11)` instead of `u11`:**
   - `split_half_set_w` never reads `u11` except via `r11 = res(u11)` (`u11 & rm` for low, `u11 >> 1` for high).
   - Cuts distinct cache keys, cache misses, and page faults by **2×**, doubling effective `SplitCache` and L0 capacity.
   - For `W <= 12`, read deduplicated `r11` bitmasks in 1 instruction via `low_r22_bits_w`/`high_r22_bits_w`.
2. **16-bit `word_mask` in top 16 bits of `SplitMeta::key` (`bits 48..64`) + `L0SplitTable::word_masks`:**
   - At `W <= 14`, `(ctx << 8) | r11` fits in `<= 48` bits, leaving 16 bits for the non-zero word mask of the 16-word `AlignedSet`.
   - Writer stores only words with bits set in `word_mask` (0 bytes written/faulted in `sets` for empty sets; <= 4 words in 1 cache line for `KNOWN13`).
   - Readers skip `sets[idx]` completely whenever `word_mask == 0` or `(word_mask & target_mask) == 0`, and promote global `lookup_and_intersects_w` hits into `L0SplitTable` (fixing the missed L0 promotion on `long_slice`).
   - Seqlock maintains `Acquire`/`fence(Release)`/`Release` on writer and `Acquire`/`fence(Acquire)`/re-check `seq` on reader (`aarch64`-sound).
   - Smart `meta`-guided `sets` prefetching avoids prefetching empty/disjoint 128 B lines.
3. **Dual-side `SplitSideCache` (`low` + `high`, self-keyed, 128-entry) with free `false`-path accumulation:**
   - Lazily boxed per worker (`0` bytes in non-split modes; reset is 8 `u64` stores).
   - When both halves are cached: 1-cycle `(wm_l & wm_h) == 0` check + ~3 ns SIMD `set_intersects`.
   - When one half is uncached: intersects with full early-exit on `true`, and caches the accumulated union for free on `false`.
4. **`SplitU33Cache` build & query speedup (`split_half_set_w`):**
   - Deduplicate `u12` entries sharing `r12` during `SplitU33Cache` build.
   - Pre-filter `s13` using `r12_mask & p23_any` before the `s12` loop.
   - Store `p22_ov: [u64; 4]` + `p22_any: u64` in `SplitU12Plan` so `r11` queries skip non-matching plans in 1 L1d cycle without touching the 1 MiB `masks` array.

### Track O30 — `V11_TOTAL` Direct Level Projection for `FactoredTables` (`6 <= W <= 12`, `tables.rs`, `lookahead.rs`)
1. **Compact forward half-tables (`low_half_fwd`, `high_half_fwd`, `low_half_fwd_valid`, `high_half_fwd_valid`):**
   - `256 KiB–2 MiB` per half (`<= 5 MiB` total at `W = 12`), built in the existing `build_half_table` loop with zero extra rule evaluations.
   - Upgrade `build_half_table` to call hoisted branchless `evolve_row_low_batch` / `evolve_row_high_batch` and only spawn parallel threads when `(num_pairs << half_bits) >= 65_536`.
2. **Exact level-wide `valid11_total` bitset replacing per-`i12` `U33[i12]` (`6 <= W <= 12`, non-`c/3`, `!BUDGETED`):**
   - Mathematical identity: for `triple_off != period`, `P_level(r11)` is independent of `cand`. Each rank-1 outer product `ml_w × mh_w` projects directly through `(low_fwd[p22l], high_fwd[p22h])` into a rank-1 rectangle `r11l_set × r11h_set` in a single L1d-resident `valid11_fac: [u64; 64]` (`32–512 B`, zero per-level `memset` via `fresh = r11h_set & !valid11_nonempty_h` overwrite!).
   - Preserves lazy `i12`/`i13` early exit via per-`i12` `done_i13` + `unmerged_i12` counter; once `unmerged_i12 == 0`, every remaining sibling candidate tests `valid11_fac` in ~5–15 ns with zero `i12` loop and zero 32 MiB `r22_bits64` accesses.

### Track O31 — `V11_TOTAL` + Lazy `ext33` + Inline Fast-Path for `PairTables` (`W = 4..=8`, `tables.rs`, `lookahead.rs`, `search.rs`)
1. **Per-level `valid11_pair: [u64; 4]` + `unmerged_i12` in `look_ahead_fast_pair_w` (`W <= 8`, `!BUDGETED`):**
   - Tests `valid11_pair` first (at `W = 7, 8`, directly on `list11` before even building `mask11`); when `unmerged_i12 == 0`, returns immediately with zero `i12` loop.
   - Whenever an `i12` finishes `done == l13_len`, projects `U33[i12]` into `valid11_pair` over `rem = t22_mask & !valid11_pair`, marks `*table22_slot = DEAD_TABLE_PTR`, and decrements `unmerged_i12`.
2. **Lazy `ext33` tables in `PairTables` (`W <= 7`, disabled when `mem_limit_enabled`):**
   - Stores `ext33(row_c2, row13)[row12] = OR_{r23 in bucket(row_c2, row13, row12)} pair_masks(row13, r23)` (`8 KiB` at `W=4`, `128 KiB` at `W=5`, `<= 2 MiB` at `W=6`, demand-zeroed `<= 32 MiB` virtual at `W=7`).
   - Prebuilt at `W <= 5` (non-atomic load!), lazy on demand at `W = 6, 7`.
   - Collapses the `for &r23 in list23 { table_mask(row13, r23) }` inner loop to **1 single load** per `i13` in `look_ahead_fast_pair_w` AND per active `row12` (bit-scanned from `mask12_bits & t23_mask`) in `look_ahead_c3_pair_w`.
   - Verified under `#[cfg(feature = "la-verify")]` against `RuleEval::evolve_row` / `pair_masks`.
3. **Inline `v11_complete` fast-path + register-held `cur_ptr` in `depth_first_core` (`search.rs`):**
   - Pre-sizes `la_levels`/`split_levels` in `ensure_decode_bufs`, keeps `cur_ptr` in a register, and splits `look_ahead_pair_w` / `look_ahead_factored_w` into an `#[inline(always)]` complete-`valid11` fast-path + `#[inline(never)]` slow path.

### Track O32 — Startup & `PairTables::build_table` Acceleration (`tables.rs`, `lookahead.rs`, `search.rs`, `mod.rs`)
1. **Lazy half-row evolution cache in `PairTables` (`W = 6..=8`):**
   - Caches `evolve_row_low_batch` (`8 KiB` at `W=6,7`) and `evolve_row_high_batch` (`8 KiB` at `W=6`, `64 KiB` at `W=7`) by half-pair with lock-free atomic bitmaps, cutting lazy `build_table` time by ~3× on short Class (b) searches.
2. **Lazy `BuildScratch` + eliminate redundant `make_flip` + `PersistentPool` `num_threads > avail` fix.**

### Track O33 — `c/3` Factored Polish & Empirical Auto-Tuning (`lookahead.rs`, `params.rs`)
1. Factorized `list11` in `look_ahead_c3_factored_w` (`6 <= W <= 12`).
2. A/B tune `W = 11` cone-vs-split auto-selection, `W = 7` `EXT33_MAX_WIDTH`, `L0_SPLIT_BITS` (`9` vs `10`), and `PersistentPool` spin ceiling against `./tools/bench_classes.sh` (short, `--long`, and `--fair`).

---

## Verification & Rollback Rules

* Every phase must pass:
  1. `cargo fmt --check` & `cargo clippy --all-targets` (default and `--all-features`, `-D warnings`) on `rust/app` and `rust/qfind-pure-rs`
  2. `cargo test --manifest-path rust/app/Cargo.toml --all-targets`
  3. `rust-anything gate rust/qfind-pure-rs` (667/667)
  4. Differential oracle `--release --features la-verify` across `W = 4..=14`, pair/factored/split/hybrid/cache/depth1-3, `-t 1` and `-t 4` (0 mismatches)
  5. Clean `--release` rebuild + `rust-anything app replay` (341/341)
  6. Interleaved `./tools/bench_classes.sh` (short 5-round + `--long` + `--fair`)
* Any sub-track that regresses a higher-priority class is tuned or reverted immediately.

---

## Outcome (2026-12-29)

* **O29 (split):** Shipped — per-level `SplitSideCache`, parallel meta+set prefetch, deferred `split_build_lists_w`, r11-keyed split cache/L0 with word masks, `SplitU12Plan` pre-filters, width-scaled `split_cache_bits` (W10/11=19, W12=21), auto-split at W>=12 and W>=10 slow. `L0_SPLIT_BITS=10` rejected.
* **O30 (factored level-wide projection):** Implemented and `la-verify`-verified in an isolated copy, then **rejected**: dense `r22` projection was 6–9× slower than the sparse candidate-derived `U33`/`r22_pairs` queries on W=9–11 factored cone cases, even with reuse thresholds.
* **O31 (pair/low-width + non-default):** Shipped — missing `bucket_entries_u8_nonempty_w7` restored, W=7 `kronecker_bkmask_w7` wired into table11/mask22/hit loops with lazy `table22` skipped, W=8 Kronecker bucket masks (128 KiB) + per-level `t22_mask` cache, `const PREBUILT` specialization and mask-free prebuilt pair loads, flat W<=5 masks, BFS/fetch prebuilt dispatch. Lazy `ext33` W=6/7, W=6 bkmask cache, and W=6..8 level-wide projection were rejected after measured regressions; c/3 level-wide projection is unsound (candidate is `row13`). Shipped width/factored dispatch for depth 1/2 and hybrid cone, ALT search modes, and specialized `-c` cache path.
* **O32 (startup/parallel):** Shipped — deferred parallel prebuild for W=6/7 before first deepen, `MODE_PAIR_PREBUILT`, prebuilt half-row/bucket-mask tables, zero-memset level caches, `Zeroable` bounds.
* **O33 (tuning):** Shipped — auto-factored W>=9, auto-split W>=10 slow, width-scaled split cache bits, adaptive W=10/11 cone-vs-split calibration; c/3 factored list11.
* **Result (`--rounds 5` short, `--long --rounds 3`, `--fair --rounds 3`, vs gcc):**
  * Short: (a) `0.553x` (+80.8%), (b) `0.555x` (+80.2%), (c) `0.560x` (+78.6%), (d) `0.458x` (+118.3%) — all within/exceeding the +70–90% target.
  * Long: (a) `0.439x` (+128%), (b) `0.404x` (+148%), (c) `0.537x` (+86.2%), (d) `0.579x` (+72.7%) — all at/above +70%.
  * Fair: det_t1 `0.432x` (+131.5%), matched_mt `0.570x` (+75.4%), non_default `0.547x` (+82.8%) — all within/exceeding target.
  * Verification: fmt/clippy clean, 16/16 unit + 341/341 trycmd/replay, 667/667 pure gate, 45/45 `la-verify` release sweep + 8 non-default extras clean, reference dirs untouched, peak RSS well under 10 GiB.
