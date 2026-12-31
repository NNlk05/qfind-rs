# qfind-rs Wave 6 Optimization Design

* **Status:** Proposed (brainstorm complete; Goldfish-reviewed; no production code changes in this goal)
* **Date:** 2026-12-29
* **Author:** NNlk05
* **Related:** `concepts_brief.md`, `docs/designs/qfind-rust-optimizations-wave5.md`, `rust/CHANGES.md` Section 15.2

## 1. Scope, Assumptions, and Success Criteria

This document is the technical companion to `concepts_brief.md`. It defines and ranks Wave 6 implementation tracks starting at O34, records the disposable experiments already run, and gives explicit midpoint and stretch paths for every weak benchmark group.

Assumptions:

- The machine is the shared 4-core Cortex-A76 Linux host. Timing varies roughly 10-20% between sessions (observed baseline medians differ 12-18% for several long/fair cases); per-case wall-time comparisons are interleaved A/B runs, while the full short-a suite result compares a separate 3-round prototype suite run against the same C binary (labeled accordingly below).
- The verified Wave 5 baseline table shown in Section 2.1 (from the Wave 5 outcome table) is the conservative anchor. Its numbers match the Wave 5 outcome table in `docs/designs/qfind-rust-optimizations-wave5.md:84-95` and `rust/CHANGES.md` Section 15.2 "Benchmark results". Fresh 5-round re-runs of short (a) and (b) are recorded because those logs were missing; they came out better than the table (0.514x/0.539x vs 0.553x/0.555x).
- Callgrind instruction counts locate hotspots; they are not wall-time predictions. Table-building code is memory-bound and can look larger in instruction counts than it is in wall time. Direct wall measurements, stop-limited probes, and profile-derived estimates are labeled separately.
- There were no human interaction gates during this brainstorm. The seven Elephant-Goldfish Model (EGM) lenses and critique rules were applied directly without nested subagents; a subsequent Goldfish review loop audited and corrected both artifacts.
- No production source, benchmark definition, C reference, or reference directory was modified. Disposable prototype source and binaries lived under `/tmp/qfind-w6-exp`, `/tmp/qfind-exp*-target`, and `/tmp/qfind-prof-*`; disposable callgrind output lived under `/tmp/cg_*.out` and `/tmp/cg_*annot.txt`. Those were removed after analysis. Disposable helper scripts `/tmp/quick_bench.py`, `/tmp/quick_bench2.py`, and `/tmp/parse_annotate.py` were also removed after analysis and are not deliverables. This goal adds only these three untracked documents: this design, `concepts_brief.md`, and `goldfish_review_report.md` (any unrelated working-tree modifications present in the environment are external to this goal).

Success criteria:

- **Minimum (required):** every group in short (a-d), long (a-d), and fair (`det_t1`, `matched_mt`, `non_default`) has geometric-mean wall-time ratio `<= 0.526x`.
- **Ideal (target, conditional on stretch gates in Section 6):** every group `<= 0.500x`. Midpoint projections meet the minimum for all groups; short (b), short (c), long (c), and long (d) need the stretch gates listed in Section 6 to reach 0.500, and `non_default` needs O35 (or the O43 fallback) for 0.500.
- No group's ratio worsens relative to its Wave 5 baseline. Priority order when trading off is (a) > (b) > (c) > (d).
- Exhaustive parity, `.dmp` compatibility, portability, safety rules, `W<=5` eager prebuild cap, and <16 GiB peak RSS remain intact.

### 1.1 Terminology and provenance

- **Benchmark definitions:** groups, exact case names, arguments, and stopping rules are defined in `tools/bench_classes.sh:105-185`. Short classes are grouped by the harness as (a) low speed/high width, (b) high speed/low width, (c) low speed/low width, (d) high speed/high width, where the intended "low speed" rule is period > 6 * offset (`AGENTS.md` Section 3). The harness itself places `c_2c7_w6_even_t1` (`-v 2c/7`, period 7, offset 2) in class (c) even though 7 > 12 is false; treat the harness group as authoritative and note this exception.
- **Fair groups:** `det_t1` is deterministic single-thread (`-t 1`) fixed-work cases; `matched_mt` compares explicit `--tables factored` and auto table mode at W=8 t4; `non_default` covers `--lookahead-depth 1/2`, `-c` cache, and `--lookahead-method hybrid`.
- **Case-name suffixes:** follow the harness arguments/auto behavior, not always an explicit flag. `_fac` indicates factored tables where the name uses it (explicit for `m_c5_w8_fac_t4`, auto at W>=9 for `a_c7_w10_fac` and similar); `_spl` indicates split lookahead (explicit for `ld_c4_w10_spl_t4`; auto split at W>=12 such as `a_c7_w12_spl`, or at W=10/11 slow cases such as `a_c7_w10_fac`, whose `_fac` name reflects table mode); `d_c4_w10_spl_t4` and `ld_c4_w10_spl_t4` pass both `--tables factored` and `--lookahead-method split`, so each name reflects the explicit split flag while table mode is also explicit. `_d1`/`_d2` mean lookahead depth 1/2; `_c18` means `-c 18` lookahead cache; `_hyb` means `--lookahead-method hybrid`; `_odd`/`_even` are symmetries; `t4`/`t1` are thread counts; `-q`/`-h` are queue and hash bits (`current/common.h:2333-2334`).
- **Measurements:** ratio = Rust median / C median (`1 + Delta/100`); group value is geomean over cases; `IQR` is the interquartile range (`q3 - q1`) and for fewer than four rounds the harness reports `max - min`. `stop-N` means the harness kills the process after N `Queue full` lines; when the case arguments match `tools/bench_classes.sh`, this is the official case rule, not a different workload. Full-run cases (`stop_N = 0`) check exact ship count when the run is `-t 1` or has a found cap, exact max depth when it is `-t 1` except width 9, and only found-vs-none parity for other multi-threaded runs (`tools/bench_classes.sh:301-313`).
- **Lookahead modes:** pair tables store one table per row pair. Factored tables store two global half-tables; cone lookahead checks full rows. `look_ahead_fast_factored_w` has a packed 16x16-bit relation path for 6<=W<=8 at DEPTH==3 and a non-packed row-OR relation path for 9<=W<=12 (W6..8 at DEPTH!=3 also use non-packed/fallback paths; W4/5 and W13/14 use the fallback at `lookahead.rs:6073-6074`). Split lookahead splits rows into half-sets; hybrid tries budgeted cone then falls back to split only when the budget overflows. Auto mode starts split at W>=12 or W=10/11 low-speed (`period > 6*offset`) and uses cone otherwise (pair or factored per table mode), but for W=10/11 high-speed factored searches it also runs an adaptive calibration after >=400 ms (`search.rs:418-429`, `902-910`, `1259-1276`; `rust/CHANGES.md:464-466`): one deepening compares cone vs split and switches to split if split wins by >8%. `ld_c5_w11_fac_t4` and `ld_c6_w10_fac_t4` meet that trigger. Run output prints the startup method only (`params.rs:1035-1041`) and does not show a later switch, so their actual mode must be verified with disposable logging or an auto-vs-forced-cone comparison, not from the printed method line. `built0`/`built1` are per-level setup flags. `U33[i12]` is the factored relation accumulated over i13 entries; `row13_known`/`known13` describe phases where the final row is fixed. `LocalSet` is a 1024-bit set; split cache uses a seqlock (`seq` + key + masked set). Symmetry modes are `SYM_*` in `params.rs`.
- **Rejected-direction shorthand:** O30 dense factored projection = materializing dense per-candidate factored `r22` projections; lazy `ext33` = on-demand W6/7 pair extension tables; W6 bucket-mask cache = a runtime per-level cache of W6 bucket masks; W6..8 level-wide pair projection = dense level-wide valid11 projection for pair tables; c/3 level-wide projection = applying that projection to c/3 phases (unsound because candidate is `row13`); `L0_SPLIT_BITS=10` = doubling L0 split cache footprint. These were evaluated and rejected in Wave 5 as recorded in `docs/designs/qfind-rust-optimizations-wave5.md:86-88` and `rust/CHANGES.md` Section 15.1 (O29/O30/O31 rejection bullets). The Wave 6 plan keeps them rejected unless new measurements justify a narrower version.
- **Additional code terms:** `r11`/`r22` are rows at lookahead positions 11 and 22; `i12`/`i13`/`i23` are indices into decoded row lists (e.g., `i13` indexes `list13`, `i12` indexes `list12`/`u33` slots, `i23` indexes half-row bucket lists); the row values are `row12`/`row13`/`row23`; `table11`/`table22` are mode-dependent table references: a pair-table pointer in pair mode or a packed factored ref in factored mode (`LookaheadLevel` has `table11_fac` and `table11_pair`; in the `use_factored_11` fast path (6<=W<=12) `table22` is not materialized and `p22l`/`p22h` derive from row halves, while the W4/5 and W13/14 fallback materializes packed `table22` at `lookahead.rs:6109-6113`); `ov11_mask` is the overlap mask for step 11; `t23_masks_pair` and `list12_filt_u8` are per-level pair-lookahead arrays (`LookaheadLevel`); `RSS` is resident set size; `RLE` means the run-length-encoded longest-partial output block; `P` marks a provisional 2-round probe/factor that must be repeated to >=3 interleaved rounds before acceptance (probe results are in Section 5, plan uses in Section 6); `BFS` = breadth-first search, `DFS` = depth-first search, `TLB` = translation lookaside buffer, `YAGNI` = you aren't gonna need it, `SRE` = site reliability engineering, `PGO` = profile-guided optimization; `la-verify` is the differential lookahead oracle feature in `rust/app`; `A1` is the factored-wrapper early-out removal experiment (refuted in E4); `A2` is the zero-copy level-list decode experiment (tentative in E4); `schedule(dynamic,1)` is the AGENTS name for the one-node dynamic pickup implemented by `cursor.fetch_add(1, Ordering::Relaxed)` at `search.rs:2234`.

## 2. Baseline and Gap Math

### 2.1 Group baselines

Sources:

- Short (a): `/tmp/bench_w6_baseline_short_a.log` (5 rounds, re-run in this goal)
- Short (b): `/tmp/bench_w6_baseline_short_b.log` (5 rounds, re-run in this goal)
- Short (c)/(d): `/tmp/bench_w5_r5_c.log`, `/tmp/bench_w5_r5_d.log`
- Long: `/tmp/bench_w5_long_r3.log`
- Fair: `/tmp/bench_w5_fair_r3_final.log`

Required wall reduction for target ratio `T` is `1 - T / baseline`:

| Group | Log ratio | Verified-table ratio | Need 0.526x (log / table) | Need 0.500x (log / table) |
|---|---:|---:|---:|---:|
| Short (a) | 0.514 | 0.553 | 0.0% / 4.9% | 2.7% / 9.6% |
| Short (b) | 0.539 | 0.555 | 2.4% / 5.2% | 7.2% / 9.9% |
| Short (c) | 0.560 | 0.560 | 6.1% / 6.1% | 10.7% / 10.7% |
| Short (d) | 0.458 | 0.458 | already met | already met |
| Long (a) | 0.439 | 0.439 | already met | already met |
| Long (b) | 0.404 | 0.404 | already met | already met |
| Long (c) | 0.537 | 0.537 | 2.0% / 2.0% | 6.9% / 6.9% |
| Long (d) | 0.579 | 0.579 | 9.2% / 9.2% | 13.6% / 13.6% |
| Fair `det_t1` | 0.432 | 0.432 | already met | already met |
| Fair `matched_mt` | 0.570 | 0.570 | 7.7% / 7.7% | 12.3% / 12.3% |
| Fair `non_default` | 0.547 | 0.547 | 3.8% / 3.8% | 8.6% / 8.6% |

### 2.2 Case-level gaps

Ratios below are derived from the harness Delta column (`1 + Delta/100`) to avoid rounding drift from two-decimal displayed medians:

| Group | Exact case | Ratio | Note |
|---|---|---:|---|
| Short a | `a_c7_w10_fac` | 0.498 | auto split lookahead, auto factored tables, W10 slow |
| Short a | `a_c7_w11_fac` | 0.461 | auto split lookahead, auto factored tables, W11 slow, short 0.12s |
| Short a | `a_c7_w12_spl` | 0.543 | auto split lookahead, W12 |
| Short a | `a_c8_w10_fac` | 0.541 | auto split lookahead, auto factored tables, W10 slow |
| Short a | `a_c8_w12_spl` | 0.532 | auto split lookahead, W12 |
| Short b | `b_c2_w7_odd_t1` | 0.880 | 2.6 ms; 67% pre-search startup |
| Short b | `b_c3_w6_even_t1` | 0.718 | 4.8 ms; lazy `build_table` 41.5% |
| Short b | `b_c3_w7_odd_t4` | 0.378 | tiny (milliseconds) |
| Short b | `b_c4_w7_odd_t4` | 0.383 | W7 pair |
| Short b | `b_c5_w8_odd_t4` | 0.475 | W8 factored auto at t4 |
| Short b | `b_2c5_w6_odd_t1` | 0.549 | W6 lazy `build_table` 24.6% |
| Short b | `b_c6_w7_even_t4` | 0.552 | W7 pair, 2.09s |
| Short c | `c_c10_w4_even_t4` | 0.665 | 0.16s, W4 pair |
| Short c | `c_c7_w7_even_t4` | 0.627 | 8.66s, W7 pair; largest time contribution |
| Short c | `c_c7_w6_odd_t1` | 0.553 | W6 pair |
| Short c | `c_c8_w6_odd_t1` | 0.556 | W6 pair, 7.68s |
| Short c | `c_2c7_w6_even_t1` | 0.523 | W6 pair, 0.22s |
| Short c | `c_c10_w5_even_t4` | 0.463 | W5 pair, already good |
| Long c | `lc_c7_w7_even_t4` | 0.630 | W7 pair, 8.75s |
| Long c | `lc_c8_w6_odd_t1` | 0.544 | W6 pair, 7.44s |
| Long c | `lc_c10_w5_even_t4` | 0.452 | W5 pair |
| Long d | `ld_c4_w10_spl_t4` | 0.589 | split W10, 0.95s, official stop-12 case |
| Long d | `ld_c5_w11_fac_t4` | 0.615 | factored W11 auto lookahead (cone, or calibrated split after 400ms), 2.76s |
| Long d | `ld_c5_w12_spl_t4` | 0.513 | split W12, 5.87s |
| Long d | `ld_c6_w10_fac_t4` | 0.606 | factored W10 auto lookahead (cone, or calibrated split after 400ms), 5.92s |
| `matched_mt` | `m_c5_w8_fac_t4` | 0.658 | W8 factored, 0.86s |
| `matched_mt` | `m_c5_w8_auto_t4` | 0.494 | W8 factored in Rust auto; C uses pair |
| `non_default` | `n_c4_w7_d1_t1` | 0.411 | pair depth 1, already good |
| `non_default` | `n_c4_w7_d2_t1` | 0.424 | pair depth 2, already good |
| `non_default` | `n_c5_w8_d2_t1` | 0.724 | W8 pair depth 2; auto-factored helps |
| `non_default` | `n_c5_w8_c18_t1` | 0.610 | W8 pair + lookahead cache |
| `non_default` | `n_c6_w7_c18_t1` | 0.609 | W7 pair + lookahead cache |
| `non_default` | `n_c7_w10_hyb_t4` | 0.574 | hybrid cone/split |

Cases contributing most to each weak group:

- **Short a:** three cases above 0.526 (`a_c7_w12_spl` 0.543, `a_c8_w10_fac` 0.541, `a_c8_w12_spl` 0.532); two below (`a_c7_w10_fac` 0.498, `a_c7_w11_fac` 0.461). All five use split lookahead, so one shared split-lookahead fix moves them.
- **Short b:** `b_c2_w7_odd_t1` (0.880), `b_c3_w6_even_t1` (0.718), `b_2c5_w6_odd_t1` (0.549), and `b_c6_w7_even_t4` (0.552) carry the geomean; `b_c2_w7_odd_t1` and the two W6 cases are startup/table-build dominated.
- **Short c:** `c_c7_w7_even_t4` (0.627) and `c_c7_w6_odd_t1`/`c_c8_w6_odd_t1` (~0.55) dominate both time and gap; `c_c10_w4_even_t4` has the worst ratio (0.665) but is only 0.16s.
- **Long c:** `lc_c7_w7_even_t4` (0.630) and `lc_c8_w6_odd_t1` (0.544) are the only meaningful contributors.
- **Long d:** all four cases are 0.51-0.62; the three above 0.58 (`ld_c5_w11_fac_t4`, `ld_c6_w10_fac_t4`, `ld_c4_w10_spl_t4`) dominate the 9.2%/13.6% requirement.
- **`matched_mt`:** both cases run the same Rust W8 factored kernel; `m_c5_w8_fac_t4` 0.658 and `m_c5_w8_auto_t4` 0.494 mean the group geomean needs a kernel-wide change, not a table-mode switch.
- **`non_default`:** `n_c5_w8_d2_t1` (0.724) and `n_c5_w8_c18_t1` are fixed by auto-factored W8; `n_c6_w7_c18_t1` (0.609) and `n_c7_w10_hyb_t4` (0.574) need the pair/process and hybrid tracks.

### 2.3 Startup versus steady-state separation

Direct wall timing (latest 9 interleaved rounds, median; timestamp when the `Starting search` line appears; an earlier run had the same 67% startup share for `b_c2_w7_odd_t1`):

| Case | Total | Pre-search startup | Search | Startup share |
|---|---:|---:|---:|---:|
| `b_c2_w7_odd_t1` (t1) | 2.55 ms | 1.71 ms | 0.83 ms | 67% |
| `b_c3_w6_even_t1` (t1) | 4.79 ms | 1.06 ms | 3.72 ms | 22% |
| `b_2c5_w6_odd_t1` (t1) | 6.39 ms | 1.22 ms | 5.17 ms | 19% |
| `a_c7_w11_fac` (t4) | 0.12 s | 0.03 s | 0.09 s | 25% |

Callgrind mix confirms the split:

- Tiny `b_c2_w7_odd_t1`: 80.4% instructions collectively in `PairTables::init_half_masks`, `Tables::build`, and `build_table`; 2.9% lookahead. The grouped figure has not been split by function; the code comment at `tables.rs:581-582` estimates `init_half_masks` itself at `<0.25 ms`.
- Tiny `b_c3_w6_even_t1`: 41.5% `build_table`, 16.9% `process`, 16.3% lookahead.
- Tiny `b_2c5_w6_odd_t1`: 31.6% `process`, 24.6% `build_table`, 24.8% lookahead.
- Deep `c_c7_w6_odd_t1`: 4.70B instructions; 67% pair lookahead (first-call fast pair 46% + post-setup built1 16% + BFS variants 5%), 14% deepen, 7% process, 0.3% table build.
- Deep W8 factored `f_c5_w8_odd_t1 --tables factored`: 80.5% `look_ahead_fast_factored_w::<8,3,false>`.
- Deep W10 factored `d_c6_w10_fac_t4` stop-4 proxy: 84.0% `look_ahead_fast_factored_w::<10,3,false>`.
- Deep W12 split `a_c7_w12_spl` stop-3 proxy: 76.9% `look_ahead_split_inner_w::<12>`, ~7-10% `ensure_split_level`, 3.6% `compute_and_store_miss_w::<12>`.
- Deep W10 split `ld_c4_w10_spl_t4` stop-12 (official long-d rule): 52.6% `look_ahead_split_inner_w::<10>`, 22.7% `compute_and_store_miss_w::<10>`, 8.2% deepen, 5.6% table build closure.

The W7 `finish_prebuild_parallel` cost shows as 28.8% of instructions in `f_c4_w7_odd_t1`, but table building is memory-bound and the block is roughly 25 ms of wall time; it matters only for sub-second W7 t1 searches and is not a main lever for deep W7 cases.

## 3. Bottleneck Findings (with code locations)

1. **`AlignedBuf` enum dispatch in every factored-table access.**
   - `AlignedBuf<T>` is an enum of `Mmap`/`Vec` with a `match self` in `Deref` at `rust/app/src/qfind/sys.rs:351-410`.
   - `FactoredTables` stores 16 hot half-table buffers as `AlignedBuf` at `rust/app/src/qfind/tables.rs:2314-2340`; helpers such as `low_r22_bits_w`/`high_r22_bits_w` (`tables.rs:3139-3193`) call `.as_ptr()` inside inner loops.
   - In the W8 factored profile, the inlined `match self` accounts for 737M instructions (5.9% of the 12.56B run) inside `look_ahead_fast_factored_w`.
   - Prototype with cached `ptr`/`len` removed the branch and measured -4.2% on `m_c5_w8_fac_t4`, -3.5% on `f_c5_w8_odd_t1 --tables factored`, -2.4% on `ld_c5_w11_fac_t4` stop-7 probe, and part of the split gains below.

2. **Split per-call overhead: bounds checks and non-inlined level setup.**
   - `ensure_split_level` (`lookahead.rs:1342-1355`) contains vector growth and is called on every split lookahead at `lookahead.rs:7727`.
   - `look_ahead_split_inner_w` reads `fac.low_half_masks[...]`/`high_half_masks[...]` with bounds checks at `lookahead.rs:7779-7780`; offsets/rows use bounds-checked slices at `lookahead.rs:7816-7819`; side caches are checked through `Option<Box<...>>` and indexing at `lookahead.rs:7804-7812`.
   - Prototype (`O34`): inline hot check + `#[cold]` grow, unchecked mask/offset/row/side-cache access after the ensure, one unchecked `split_levels` index. Interleaved per-case probes improved 9.9-17.2% on short-a split probes (2.4-10.5% on official long-d split probes; 10.5% provisional P); a separate 3-round suite run against the same C binary measured short-a 0.421x (cross-run ratio-to-C, not interleaved baseline-vs-prototype; log `/tmp/bench_w6_exp_short_a.log`).

3. **W=8 auto table selection leaves single-threaded runs on pair tables.**
   - `choose_table_mode` (`params.rs:153-159`) selects factored at `width >= 9`, or `width >= 8 && num_threads > 1`. C's auto path uses pair tables below W=10.
   - On `f_c5_w8_odd_t1`, explicit factored is 2.965s vs pair 3.934s (-24.6%, 3 rounds, `/tmp/w6_exp_w8_auto.log`). On `n_c5_w8_d2_t1` and `n_c5_w8_c18_t1`, factored is 10.5%/12.1% faster in 2-round CLI probes (provisional; repeat with >=3 rounds before acceptance).
   - Output effect: two valid search replay fixtures (`regress-01-c5-w8-odd`, `trap-150-r`) change the `Lookup tables:` summary and trace lines; final ship/depth results are identical. The help-text corrections update `cli-help` and `err-no-args` fixtures unconditionally (standalone docs fix); only if O35 is adopted do the two search fixtures also change (O35 in Section 4). The fair `det_t1` premise comment at `tools/bench_classes.sh:162` allows only W9 auto-factored, so O35 requires fair-suite policy sign-off and its `det_t1` gain is excluded from plan accounting. `rust/CHANGES.md:460` (Section 14.3) also notes W8 t1 pair was kept for narrow `c/6 w8 -t 1` speed, so O35 must probe that workload.

4. **Hybrid cone accounting repeats work and cannot switch per level.**
   - Hybrid case 2 at `lookahead.rs:1646-1723` (inside `look_ahead_depth3_uncached`, `lookahead.rs:1572-1783`) calls the budgeted cone on every candidate. A valid candidate returns before the budget check; a missing candidate that exceeds budget falls back to a full split call after partial cone work, while one that finishes within budget returns 0 without split.
   - Baseline binary on `n_c7_w10_hyb_t4`: hybrid 2.190s, pure split 1.508s, pure cone 1.679s (earlier probe); with the O34 prototype pure split is 1.280s.
   - Per-level `hybrid_split` flag had no effect (2.266s vs 2.12s baseline) because hits bypass the overflow. A worker-persistent switch set on the first budget overflow measured 2.190s -> 1.614s (-26.3%) in the first run and 2.056s -> 1.607s (-21.8%) in the second run; both baseline comparisons are O34+O40 binaries vs baseline repo, because the experimental binary contained O34. The isolated switch effect in the second run is 1.607s vs O34-only 2.192s (-26.7%).

5. **Factored cone copies level lists and spends most time in U33 updates.**
   - `look_ahead_fast_factored_w` built1 initialization decodes `list12`/`list13` into scratch and copies with `extend_from_slice` (`lookahead.rs:5219-5240`). The profile also shows 866M instructions in `copy_nonoverlapping` inside the W=8 factored function. A zero-copy `decode_rows_into_w` variant measured -1.7% on `f_c5_w8_odd_t1 --tables factored` (2.994s -> 2.942s); below the 2% conclusive threshold, so tentative.
   - The factored wrapper at `lookahead.rs:2957-3014` reloads `table11_fac` and recomputes `ov11_mask` before calling `look_ahead_fast_factored_w`, which reloads `table11_fac` and recomputes `ov11_mask`/`r11` bits at `lookahead.rs:5174-5204`. Removing the wrapper early-out as implemented was slower (2.994s -> 3.103s), likely from code-size/register pressure; any future deduplication must be measured.
   - W=9..12 non-packed U33 accumulation (`lookahead.rs:5970-6055`) has the hottest line in the W10 factored profile: `*u33_u32.add(r22h) |= ml32` at 112.8M instructions (7.4% of the 1.53B instruction profile), with `m &= m - 1` at 75.2M and the loop check at 37.6M.
   - W8 uses a different packed 16x16-bit U33 expansion (`lookahead.rs:5347-5708`) inside the same `look_ahead_fast_factored_w` function (80.5% of the whole `f_c5_w8_odd_t1 --tables factored` run); the inner `while m11`, `while m23`, `while hit_l`/`hit_h` loops and four-lane `EXPAND_U16_MASK` outer-product expansion dominate. (`while m != 0` is the W>=9 non-packed loop at `lookahead.rs:6029-6039`, not the W8 packed loop.)

6. **W=6/W=7 pair lookahead re-initialization and W6 table builds.**
   - In the `c_c7_w6_odd_t1` profile, `look_ahead_fast_pair_w` (`lookahead.rs:3063-4300`) is 46% of instructions while post-built1 `look_ahead_pair_built1_w` (`lookahead.rs:2452`) is 16% (W7 deep profiles show the same first-candidate pattern but are not quoted as exact shares): the first candidate at each new level pays full built1 setup and main loop.
   - Built1 setup writes `[u64; 4]` masks into `lvl.t23_masks_pair` for all i13 even at W6 where only one u64 is needed (60M instructions in the `c_c7_w6_odd_t1` profile), and builds `list12_filt_u8` (about 70M instructions there); W7 profiles show the same pattern.
   - `init_half_masks` already builds W6..W8 half-row/evolve/mask tables (`tables.rs:583-702`, with W7/W8-specific bucket-mask tables gated at `tables.rs:603-604`; W6 already uses `kronecker_mask_w` at `tables.rs:1151-1167`/`1202-1266`), and W6 pair tables already have bucket-mask/entry helpers and inline `bkmask` layout (`tables.rs:1391-1413`, `1423-1429`, `1457-1470`, `1502-1518`). What W6 lacks is the W6-specific Kronecker bucket-mask half-table data/helpers analogous to `kronecker_bkmask_w7_pairs`/`w7`/`w8` (`tables.rs:713-775`); that plus BFS successor enumeration is O38b's unproven prototype artifact. Tiny W6 cases build full pair tables lazily (`build_table` at `tables.rs:1683`), 41.5% of `b_c3_w6_even_t1` and 24.6% of `b_2c5_w6_odd_t1`; BFS successor enumeration (`process`/`fetch_successors`, `search.rs:615` and `search.rs:1326-1425`) also calls `table_for*` and triggers `build_table`, not only lookahead. A Wave 5 runtime W6 bucket-mask cache was rejected; W6 already has precomputed half tables, so O38b's remaining prototype artifact is W6 bucket-mask/bucket-entry data plus BFS successor enumeration from masks, still unproven.
   - W7 `init_half_masks` (`tables.rs:583-702`) is called eagerly from `Tables::build` at `tables.rs:3456`; the code comment estimates `<0.25 ms` at startup, and the grouped startup share for `b_c2_w7_odd_t1` is 80.4% instructions across `init_half_masks`, `Tables::build`, and `build_table`.

7. **Queue/visit/process overhead on pair-heavy searches.**
   - `process` (`search.rs:615`), `deepen` (`search.rs:854`), `deepen_single_mode` (`search.rs:2145-2204`), `is_visited_with_prefix`, the production same-state helpers, and queue accessors account for 15-25% of W6/W7 instruction mixes. In the `c_c7_w6_odd_t1` profile, queue row/parent arithmetic lines are 35M/32M instructions and deepen is 14%; the `c_c7_w7_even_t4` profile shows the same qualitative pattern.
   - Production visited code is `same_state_with_path` (`queue.rs:466-488`), `same_state_flipped_with_path` (`queue.rs:491-513`), and `is_visited_with_prefix` (`queue.rs:516-541`); `same_state`/`same_state_flipped` at `queue.rs:543-583` are `#[cfg(test)]` only. `Queue::row`/`parent`/`parent_offset` (`queue.rs:200-226`) are already `#[inline(always)]`, so work there means reducing call sites or base-index arithmetic, not adding inline attributes.

## 4. Wave 6 Tracks (O34+)

Each track is independently testable and has a revert condition. Priority follows `AGENTS.md`: low-speed/high-width (a) first, then high-speed/low-width (b), then low-speed/low-width (c), then high-speed/high-width (d). Track IDs are identifiers, not rank.

### 4.0 Execution order and priority mapping

| Stage | Order | Track | Primary classes | Why this position |
|---:|---:|---|---|---|
| 1 | 1 | O34 | (a), (b), (d), and fair cache cases | Highest measured value; satisfies short (a) minimum and ideal |
| 1 | 2 | O40 | (a) (`n_c7_w10_hyb_t4` is W10 slow) | Measured hybrid gain; residual class (a) |
| 1 | 3 | O35 (conditional) | (b) (`non_default` W8 cases) | Large gain but requires fair-suite policy sign-off |
| 2 | 4 | O38a + O38b (experiment-gated) | (b) short-b W6/W7; (c) short/long-c | Needed for short-b/c and long-c paths |
| 2 | 5 | O37a (W8 factored) | (b) `matched_mt`, short-b W8 | Class (b) before class (c) residual |
| 2 | 6 | O39 | (b) pair/cache cases; (c) | Supports all pair-heavy groups; class (b) and class (c) split |
| 2 | 7 | O44 (experiment-gated stretch) | (b) short-b deep; (c) short-c/long-c deep | Unlocks short-b/c and long-c deep stretch factors; drop if gates fail |
| 2 (conditional) | 8 | O43 (only if O35 rejected/reverted) | (b) W8 non-default fallback | Evaluates W8 pair-auto recovery at a >=3.5% keep floor; record keep/abandon at Stage-2 exit |
| 3 | 8 | O36 | (d) long-d split; (a) short-a margin | Class (a) short-a already met by O34; O36's main value is class (d) |
| 3 | 9 | O37b (W9-12 factored) | (d) long-d factored | Class (d) last |

Order in the table is priority, not strict sequencing: O38b gates are measured on the completed Stage-2 candidate containing O38a+O39, so O38b integration follows O39 even though O38b is listed ahead for priority. O43 is triggered only if O35 is rejected/reverted.

Long (a) and (b) suites already meet both targets and are not targeted; O34/O36 may help long (a) split cases, O37a may help long (b) W8 factored cases but no plan gain is claimed for either.

### O34 - Branch-free table buffer access and split hot-path cleanup (Stage 1, highest measured value)

- **Mechanism:** Replace `AlignedBuf` enum `Deref` matching with a struct holding cached `ptr`/`len` plus private storage enum, and add inherent `as_ptr`/`as_mut_ptr`/`len`/`is_empty`. In split lookahead, make `ensure_split_level` inline with a `#[cold]` grow routine, retrieve `split_levels`/`split_side_caches` via one checked/ensured pointer, and use unchecked mask/offset/row/side-cache access after bounds are established by construction.
- **Files/functions:** `sys.rs:351-410` (`AlignedBuf`, `Deref`), `lookahead.rs:1342-1355` (`ensure_split_level`), `lookahead.rs:7713-7869` (`look_ahead_split_inner_w`), `lookahead.rs:7387-7710` (`look_ahead_split_loop_w`).
- **Expected effect (measured):** Interleaved per-case probes: short-a split probes W12 stop-3 `-15.9%`, W10 stop-4 `-14.7%`/`-17.2%`, W11 stop-2 `-9.9%`; official long-d-rule probes `ld_c5_w12_spl_t4` stop-5 `-10.5%` (2 rounds, provisional) and `ld_c4_w10_spl_t4` stop-12 `-2.4%`; factored W8 `m_c5_w8_fac_t4` `-4.2%` and `m_c5_w8_auto_t4` `-5.4%`; factored `ld_c5_w11_fac_t4` (W11) `-2.4%` (4 rounds) and `ld_c6_w10_fac_t4` (W10) `-3.6%` (2 rounds, provisional P). A separate 3-round full short-a suite run against the C binary measured group 0.421x versus baseline log 0.514x; conservative plan uses the interleaved proxy 0.439 log anchor (0.472 table-anchored derived value).
- **Effort:** Medium: one small `sys.rs` type change plus localized split-kernel cleanup. Needs `unsafe impl Send/Sync` with safety comments for `AlignedBuf`, and portable builds.
- **Risks/traps:** `AlignedBuf` size changes can affect code layout; keep `Drop` exact (storage owns memory); do not change capacity/length semantics; keep `#[cold]` grow logic exact; keep safety comments on all new `unsafe`; `#![forbid(unsafe_code)]` stays in pure crate.
- **Acceptance (track):** short (a) group <=0.48 in 5-round `--class all`; split probes: short W10/W12 >=8% reduction and `ld_c5_w12_spl_t4` stop-5 >=8% (repeat 2-round probe to >=3 rounds) and `ld_c4_w10_spl_t4` stop-12 >=2%; factored W8 `m_c5_w8_fac_t4`/`m_c5_w8_auto_t4` >=3%, explicit proxy `b_c5_w8_odd_t4` >=3% (or short-b midpoint rises); factored `ld_c5_w11_fac_t4` >=2% and `ld_c6_w10_fac_t4` >=2% (repeat P); `la-verify` smoke (including pair W6/W7 and split W11) exits 0/124; replay 341/341; peak RSS unchanged within 1%. Stage gate: no group ratio worsens above baseline in full suites.
- **Revert:** revert the split unchecked/inline part if `ld_c4_w10_spl_t4` or any long-d case worsens >1%, if the short-a <=0.48 or split probe gates (<8% short split, <2% `ld_c4_w10_spl_t4`) are missed, or if replay/parity fails; keep `AlignedBuf` independently only if it clears its own factored/split gains (>=2-3%) without regression; a track that misses acceptance cannot ship as accepted without a written waiver.

### O35 - Auto-select factored tables at W=8 for all thread counts (Stage 1, conditional on fair-suite policy)

- **Mechanism:** Change `choose_table_mode` auto condition from `width >= 8 && num_threads > 1` to `width >= 8` so single-threaded W8 uses factored tables. Update the `--tables auto` help text in `params.rs:248-253` (standalone documentation correction regardless of whether O35 is adopted) (currently "per-pair below width 10, factored from 10", already stale after Wave 5 W9 auto-factored). Also fix the adjacent stale help/comment texts: `--lookahead-method` (`params.rs:254-257`, "auto = split from width 12, cone below") omits W10/11 slow auto-split and calibration; `--split-cache-bits` (`params.rs:265-267`) still prints "default: 22 = 1152 MB" though width-scaled defaults are 19/21/22 and also claims "Larger is faster at width 11 and above" though W11 is untested and W12 speedup is only optional O41; and the `choose_table_mode` comment at `params.rs:153-159` says W8 t1 pair-table ordering is preserved (stale if O35 is adopted; add an O35 note or update it). Regenerate `cli-help` and `err-no-args` unconditionally (standalone docs fix). Only if O35 is adopted do the two search fixtures (`regress-01-c5-w8-odd`, `trap-150-r`) also change.
- **Files/functions:** `params.rs:153-159` (`choose_table_mode`), `params.rs:248-267` (`--tables auto`, `--lookahead-method`, and `--split-cache-bits` help text).
- **Expected effect (measured):** `f_c5_w8_odd_t1` 3.934s -> 2.965s (-24.6%, 3 rounds, `/tmp/w6_exp_w8_auto.log`); `n_c5_w8_d2_t1` -10.5%, `n_c5_w8_c18_t1` -12.1% in 2-round provisional probes; with O34, `n_c5_w8_d2_t1` 3.061/3.525 = -13.2% and `n_c5_w8_c18_t1` 4.477/5.203 = -14.0% (2-3 rounds). `matched_mt` and `b_c5_w8_odd_t4` are already factored at t4 and unchanged.
- **Fair-suite policy gate (must be resolved before implementing):** `f_c5_w8_odd_t1` belongs to `det_t1`, whose harness comment (`tools/bench_classes.sh:162`) promises identical trees except W9 auto-factored; O35 changes its tree/trace. Obtain explicit maintainer sign-off and record it in `rust/DECISIONS.md` (or the change description if DECISIONS is not updated for performance heuristics). Do not count O35's `det_t1` timing in fair fixed-work evidence. If accepted, ask the maintainer to update the fair-suite comment at `tools/bench_classes.sh:162` separately; this implementation goal must not edit benchmark scripts. If rejected, keep W8 pair auto and use O43 fallback.
- **Other risk (`c/6 w8 -t 1`):** Wave 5 notes W8 t1 pair was kept partly for narrow `c/6 w8 -t 1` speed. Before adoption, run a 5-round interleaved pair-vs-factored probe on both `-r B3/S23 -v c/6 -w 8 -s odd -f 1 -t 1` and `-s even`; revert O35 if either regresses >2% (no implicit per-case carve-out).
- **Fixture updates (two help files mandatory regardless of O35; plus two search files if O35 adopted):** search fixtures `regress-01-c5-w8-odd.stdout` and `trap-150-r.stdout` change `Lookup tables:` and trace lines; the mandatory `--tables auto` help update also changes `cli-help.stdout` and `err-no-args.stdout`. For the two search fixtures, run their fixture arguments with the implementation binary, confirm ship count/max depth and longest-partial RLE block are unchanged (`regress-01`: `0 spaceships found`, `Maximum depth reached: 159`), and verify the diff contains only expected table/trace lines. For `cli-help` and `err-no-args`, verify only the expected help-text diff and exit status (no ship/depth/RLE check applies). Record the reason in the change description.
- **Memory:** baseline W8 t1 pair peaks in the logs are 20-36 MB (`f_c5_w8_odd_t1` 20 MB, `n_c5_w8_d2_t1` 20 MB, `n_c5_w8_c18_t1` 36 MB); factored t4 peaks are 14 MB (fair log: `m_c5_w8_fac_t4`/`m_c5_w8_auto_t4` Rust peaks 14 MB; `b_c5_w8_odd_t4` 14 MB). Measure converted t1 RSS during acceptance and require <= baseline.
- **Effort:** Tiny code change; small help/fixture update; policy sign-off.
- **Acceptance (track):** W8 t1 factored vs pair >=20% on `f_c5_w8_odd_t1` (relative evaluation only); with O34, track gates are `n_c5_w8_d2_t1` >=12% and `n_c5_w8_c18_t1` >=12% (measured factors: d2 0.868 from 3-round E3 = 13.2%; c18 0.860 from 2-round P E3 = 14.0%); no `c/6 w8 -t 1` regression >2%; help text consistent with policy; help fixtures updated regardless of O35 and, if O35 adopted, the two search fixtures updated with documented reason (four files when adopted; two help files if rejected); replay 341/341; RSS <= baseline. Stage-1 cumulative gate with O34+O40+O35 (when approved): `non_default` <=0.501 raw proxy pending c18 repeat, target <=0.500. The with-O34 own gates (both >=12%) and the cumulative gate are separate: if O35 meets both own gates (>=12%) but the cumulative misses 0.501 (for example both cases at 12.5%, giving ~0.503), record O35 approved with a provisional cumulative-miss record and continue to Stage 2; final gate decides, do not roll back O35 for the cumulative miss alone. If an own gate is missed (<12% on either case), that is an O35 gate failure handled by the Revert rule (fallback/O43 branch). Without O35, Stage-1 non-default is ~0.525.
- **Revert:** if fair policy rejects the auto difference, or `c/6 w8 -t 1` regresses >2%, or any W8 search produces different ship count/max depth against C or replay fixtures, or a with-O34 own gate is missed (<12% on `n_c5_w8_d2_t1` or `n_c5_w8_c18_t1`; route to fallback/O43).

### O36 - Split miss-path and side-cache optimization (Stage 3, long-d and short-a split cases)

- **Mechanism:** Target the miss-path work behind the 22.7% `compute_and_store_miss_w` instruction share on `ld_c4_w10_spl_t4` stop-12. First add temporary counters in a disposable build to split `compute_and_store_miss_w` (`lookahead.rs:505-544`), `split_half_set_w` (`lookahead.rs:6752-7148`), `SplitU33Cache` (`lookahead.rs:857-861`) and its setup inside `split_half_set_w` (`6825-6987`), and `store_set_masked_relaxed`/seqlock publication. Then optimize the measured largest sub-block: reduce repeated union computation (prefer cached `SplitU33Cache` plans/entries when its per-half key `ctx` repeats (`sl.u33_cache[half_idx].ctx` at `lookahead.rs:6830`; setup is inside `split_half_set_w` at `lookahead.rs:6825-6987`, while `(half_a, ctx)` is the `SplitSideCache` key at `885-891`); hoist mask bases and per-level offsets), streamline `store_set_masked_relaxed` while preserving the invariant that every word covered by `word_mask` is explicitly written (destination slots can retain stale words from older keys, so skipping masked zeros is not a valid optimization), and inspect `SplitSideCache` key-sync/set writes for `known13` (four-word fast path). Keep the seqlock memory ordering unchanged. Do not increase split cache bits for this track and never `L0_SPLIT_BITS=10`.
- **Files/functions:** `lookahead.rs:505-544` (`compute_and_store_miss_w`), `lookahead.rs:548-635` (`lookup_direct_w`), `lookahead.rs:6752-7148` (`split_half_set_w`), `lookahead.rs:7152-7240` (`split_compute_union_w`), `lookahead.rs:857-861` (`SplitU33Cache`), `lookahead.rs:820-834` (`L0SplitTable`), `lookahead.rs:865-937` (`SplitSideCache`, `sync_key` at 885-891, `store` at 901-937), `lookahead.rs:112-118` (`store_set_masked_relaxed`), `lookahead.rs:7387-7869` (split loop/inner).
- **Expected effect:** A 20-30% reduction in miss-path work yields ~5-7% on `ld_c4_w10_spl_t4` and ~1% on short-a W12. Plan assumes 6% beyond O34 on `ld_c4_w10_spl_t4` and 4% beyond O34 on `ld_c5_w12_spl_t4`; the 4% W12 target is an unproven gate (the cited W12 profile only shows 3.6% compute_and_store_miss_w share; if W12 delivers ~1%, long-d midpoint is ~0.520, still under 0.526). Plan also assumes 4% on `n_c7_w10_hyb_t4` from O36 beyond O40 (`0.782*0.96`), gated below.
- **Effort:** Medium-high: concurrency-safe seqlock protocol must remain correct; changes touch shared cache invariants.
- **Risks/traps:** Never weaken memory ordering or seqlock validity; preserve cross-platform atomics; keep the word-mask/stale-slot invariant explicit; do not widen cache bits without O41 memory exception; preserve L0 table initialization semantics; keep key packing unchanged.
- **Acceptance (track):** minimum gate: `ld_c4_w10_spl_t4` improves >=5% beyond O34 in full 3-round `--long` (combined vs Wave 5 baseline depends on O34's actual measured factor; at the 2.4% O34 factor it is ~7.3%) and `ld_c5_w12_spl_t4` does not regress, short (a) does not regress, `la-verify` clean, RSS <= baseline. Midpoint gate (needed for the 0.516 plan): `ld_c4_w10_spl_t4` >=6% and `ld_c5_w12_spl_t4` >=4% beyond O34. Hybrid gate for the 0.96 plan factor: `n_c7_w10_hyb_t4` improves >=4% versus an O40-only build (if not, drop the 0.96 factor from plan/fallback; fallback group then becomes ~0.506 and O43's uniform >=3.5% per-W8-case keep floor still reaches <=0.500). Calibration branch: because O36 and O37b can change the cone-vs-split calibration outcome (`search.rs:418-429`/`902-910`/`1259-1276`), re-record the auto-selected mode on the final candidate build containing both O36 and O37b (after either track changes) and use that final mode for gating; if final auto mode selects split on `ld_c5_w11_fac_t4` or `ld_c6_w10_fac_t4`, O36 takes an additional >=8% auto-mode gain gate on that case (replacing O37b's factor there); if the applicable gate is missed on one factored case, long-d midpoint is ~0.527; if missed on both, ~0.538; either case requires re-plan before claiming 0.526. Stretch gate for long-d 0.500 (with O37b plan unchanged): `ld_c4_w10_spl_t4` improves >=17% total beyond O34 (i.e. the 6% midpoint plus an additional ~11.7%; 1 - 0.94*0.883 ≈ 17%).
- **Revert:** any parity/replay failure, or no >=5% improvement beyond O34 on `ld_c4_w10_spl_t4` after 3 rounds, or any long-d case worsens >1%.

### O37 - W=8 (O37a, Stage 2) and W=9..12 (O37b, Stage 3) factored kernel optimization (matched_mt + long-d factored cases + b_c5_w8_odd_t4)

- **Mechanism:** Attack the 80-84% factored lookahead hotspot measured in W8 and W10 profiles:
  1. Zero-copy decode of level `list12`/`list13` directly into per-level Vecs (`decode_rows_into_w` style; `rows_w` at `tables.rs:2947`). Measured -1.7% on `f_c5_w8_odd_t1 --tables factored`, below the 2% conclusive threshold; repeat before counting it.
  2. **O37b (W>=9 non-packed path):** reduce U33 update cost (`lookahead.rs:5970-6055`) by unrolling/batching the four overlap lanes and avoiding recomputation of `ml`/`mh_ov`. Hypothesis tests, each measured before keeping: (a) lane packing for W10/W11 outer products only if a 3-round targeted probe beats the current row-OR loop by >=3% on `ld_c5_w11_fac_t4` stop-7 and/or `ld_c6_w10_fac_t4` stop-7 with no regression (>1%) on either targeted probe and no W8 regression; (b) bounded complete-U33 cache per worker for W9/W10 only: entries are 16 u64 (128 B) plus 8 B key = 136 B; test 512/1024/2048 entries (2048 ≈ 272 KiB/worker), kept only if hit rate >=20% and wall-time gain >=2% on the W10 probe `ld_c6_w10_fac_t4` stop-7 (and an optional W9 probe) with RSS delta <=1 MiB/worker. Do not include W11 in this cache; a separate optional W11 cache has 32-u64 entries (264 B) and a 1024-entry cap (~264 KiB/worker) and would need its own >=2% gate on `ld_c5_w11_fac_t4`.
  3. **O37a (W8 packed path):** evaluate `FacW8U33Cache` size (`FAC_W8_U33_BITS` at `lookahead.rs:961-1008`, default 8192 entries = 320 KiB; test 4096/8192/16384) against `m_c5_w8_fac_t4` with 5 interleaved rounds; keep a smaller size only if within 1% of best and total cache bytes/worker decrease, or a larger size only if gain >=1% (5 interleaved rounds for this <2% gate) and RSS delta <=1 MiB/worker. A 16384-entry W8 cache adds 320 KiB/worker (~1.25 MiB at t4, ~8.9% of the ~14 MB W8 factored peak), so it requires either actual case RSS delta <=10% or the written >10% memory justification; if the delta exceeds 10% without justification, keep 8192 or a smaller validated size. Skip cache work when `row13_known` gives `list13` length 1; hoist lane shifts and reduce mask operations in the four-lane `EXPAND_U16_MASK` expansion, keeping a change only if `m_c5_w8_fac_t4` or `m_c5_w8_auto_t4` improves >=2% (3 rounds) with no width regression.
  4. Revisit wrapper/prefix dedup only as a measured refactor; `A1` regressed +3.7% and must not be repeated unchanged.
- **Files/functions:** `lookahead.rs:5096-6204` (`look_ahead_fast_factored_w`), `lookahead.rs:961-1008` (`FacW8U33Cache`), `lookahead.rs:2957-3014` (`look_ahead_factored_w`), `tables.rs:2947` (`rows_w`), `tables.rs:3139-3193` (`low/high_r22_bits_w`).
- **Scope/priority:** O37a (W8 packed) is priority class (b); O37b (W9-12 non-packed) is priority class (d) only (long-d factored cases). It does not serve long-a cases, which are all split-lookahead cases served by O34/O36.
- **Expected effect:** O34-only proxy for `matched_mt` is 0.543 (from per-case factors -4.2%/-5.4%). O37a needs about 3.1% more for the 0.526 minimum and ~7.9% more for 0.500; minimum floor >=3.2% per case (0.543*0.968≈0.526), midpoint/ideal gate >=8% per case to reach ~0.499 (includes tentative 1.7% A2; ~6.4% kernel work still to prove). O37b plan target is 8% additional beyond O34 on `ld_c5_w11_fac_t4` and `ld_c6_w10_fac_t4`, bringing long-d to ~0.516 with O36. Before measuring, verify adaptive calibration's selected mode on those two cases, and re-record it on the final O36+O37b candidate build because both tracks can change calibration: if final auto calibration switches to split, O37b gains apply only to the cone portion and must be measured with `--lookahead-method cone` for kernel attribution while the auto-mode gate and split-portion attribution go to O36; in cone mode the 0.500 stretch requires ~6% more on each factored case beyond that 8% (≈14% total beyond O34); if calibration selects split, O37b's stretch is unavailable and only O36's `ld_c4_w10_spl_t4` branch remains.
- **Effort:** High: core numerical kernels with subtle watermark invariants and packed-lane layout.
- **Risks/traps:** Incremental U33 watermark invariant from `AGENTS.md`: when returning `true` early mid-inner-loop in a memoized level cache (for example `U33[i12]`/`done_i13`), store `done = i13` (not `i13+1`) so later sibling candidates finish the slice; completed-loop paths that have fully processed i13 may store i13+1; `u8` wrap-decode guard (`mask != 0`) for `fac_wrap_len`; do not reintroduce dense O30 projection or lazy W6/7 `ext33`; test every kernel change with `la-verify`; watch RSS for any U33 cache; every sub-experiment must clear its stated numbered gate above or be discarded.
- **Acceptance (track):** O37a incremental vs O34-only build: the 3.2% floor assumes the measured O34 factors (-4.2%/-5.4%, O34-only group 0.543) and gives 0.526; >=8% per case is the Stage-2 midpoint/ideal gate (0.543*0.92≈0.499), and `b_c5_w8_odd_t4` improves >=8%. The binding threshold is absolute: matched_mt <=0.526 minimum and <=0.500 ideal after O34+O37a (if O34 only reaches its >=3% floor, O34-only is ~0.553 and O37a needs >=5% for 0.526 / >=9.6% for 0.500). Conservative acceptance gates are >=5% (for 0.526 at O34's 3% floor; exact break-even ~4.87%, so 4.9% already meets) and >=8% (for 0.500 at measured O34; exact break-even ~7.86%, so 7.9% already meets); results in 3.2-4.8% at the floor or 3.2-7.8% at measured O34 record the corresponding miss. Peak RSS <16 GiB and no material increase over Wave 5 (O37a cache follows the <=10%/justification rule above). O37b incremental vs O34-only build: re-record the final auto calibration mode on the final O36+O37b candidate build before gating; in final cone mode (or forced `--lookahead-method cone` for kernel-only attribution) `ld_c5_w11_fac_t4` and `ld_c6_w10_fac_t4` each improve >=8% (midpoint; stretch ~14%); if final auto mode selects split on a case, O36 takes the >=8% auto-mode gate on that case and O37b's cone gain is reported separately; all sub-experiments that fail their stated >=1-3% gates are reverted; W11 cache is excluded from the W9/W10 cache gate.
- **Revert:** any kernel sub-change that fails its stated microbenchmark gate or regresses another width; revert sub-change independently. If A2 repeat does not clear 2%, drop it from the plan.

### O38 - W=6/W=7 pair lookahead and startup optimization (Stage 2, short b/c, long c)

- **Mechanism (split into committed O38a and experiment-gated O38b):**
  - **O38a (committed):** Compact per-width level state: for W6 store one `u64` and for W7 two `u64` masks where current `[u64; 4]` writes 32 bytes per i13; reduce built1 re-init work in `look_ahead_fast_pair_w` / `look_ahead_pair_built1_w` without adding a per-level cache (smaller mask storage, avoid redundant writes/clears; keep incremental watermarks). This is not the rejected W6 bucket-mask cache.
  - **O38b (experiment-gated, not assumed until measured):** Two candidate startup hypotheses must first be prototyped in a disposable copy and pass wall-time gates before entering production:
    1. **W7 half-mask relocation:** `Tables::build` currently calls `pt.init_half_masks` unconditionally in the pair branch (`tables.rs:3453-3459`), and `init_half_masks` internally gates W6..W8 (`tables.rs:585`) with W7/W8 bucket-mask tables at `603-604`. Relocate only the width==7 initialization to first deepening (`deepen` at `search.rs:854`, before the `finish_prebuild_parallel` call at `search.rs:884-897`; definition `tables.rs:792`), keeping W6/W8 eager. BFS `process()` calls lookahead (`search.rs:801-812`), so W7 BFS runs would use the `pt.table_for_p` fallback (`lookahead.rs:3108-3115`) plus the W7 no-bucket-mask decode else (`lookahead.rs:2331-2342`), and the `c/3` pair kernel `look_ahead_c3_pair_w` (`lookahead.rs:4305-5076`) also sees the deferred mask tables, with `has_w7_bkmask` checks at `4337-4339` and W7 bucket-decode fallback at `4380-4394`; both pair kernels must be covered by the W7 regression tests. Measure net wall effect on `b_c2_w7_odd_t1` (BFS-only) and deep W7 cases (`b_c6_w7_even_t4`, `c_c7_w7_even_t4`). Gate uses one metric, total reduction versus the standalone Wave 5 baseline, measured in a disposable build containing O38a+O39 (a completed Stage-2 candidate) with and without O38b; prototypes are created before integration on that candidate, not on an O38b-only tree without O39. Integrate the relocation only if total `b_c2_w7_odd_t1` reduction >=10% and no W7 case regresses >1% (Section 6 stretch for `b_c2_w7_odd_t1` is 13% total; an 8% incremental gain on the 5% O38a+O39 midpoint compounds to ~12.6% total, below/near the 13% stretch level (reaching 13% needs ~8.4% incremental); the `<0.25 ms` comment caps a standalone gain near 9.8%, so 13% requires the comment estimate to be low or a contributing O38a/O39 gain). The `<0.25 ms` code comment for `init_half_masks` and the unsplit 80.4% grouped profile mean the net gain is unproven until measured. Do not add eager W7 `prebuild_all`.
    2. **W6 mask-based table elimination:** A disposable prototype may test W6 half-table Kronecker bucket masks distinct from the rejected runtime "W6 bucket-mask cache"; because the names are close and Wave 5 rejected a W6 bucket-mask cache after measured regression, no W6 mask work is implemented unless (a) the prototype is demonstrated to be a different construction (precomputed half tables, not a runtime cache), and (b) it produces total wall-time reduction >=10% versus the standalone baseline (measured with and without the hypothesis in the same completed Stage-2 candidate containing O38a+O39) on at least one of `b_c3_w6_even_t1` or `b_2c5_w6_odd_t1` with no regression (>1%) on the other, including BFS successor enumeration (`fetch_successors` at `search.rs:1326-1369` / `fetch_successors_mode` at `1373-1425`; lookahead alone cannot eliminate BFS table builds) and no W6 deep regression >1%; it must preserve existing deterministic W6 successor/output ordering or define and approve the affected replay fixtures before integration (Section 7 replay gate otherwise limits fixture updates to O35's files), with replay 341/341. Stretch factors (0.89 on both W6 startup cases) require total >=11% on both. If BFS integration is not built or fails the gate, drop this O38b W6 hypothesis and remove only its 11% stretch thresholds/factors; the O38a+O39 midpoint factors (0.95) remain.
- **Files/functions:** `tables.rs:583-775` (`init_half_masks`, `kronecker_bkmask_w7/w8`), `tables.rs:1423` and `1502` (W6 bucket helpers), `tables.rs:1683` (`build_table`), `tables.rs:3456` (`Tables::build` call), `tables.rs:792` (`finish_prebuild_parallel`), `lookahead.rs:2274-2953` (`look_ahead_pair_w`, `look_ahead_pair_built1_w`), `lookahead.rs:3063-4300` (`look_ahead_fast_pair_w`), `lookahead.rs:1009-1105` (`LookaheadLevel`), `search.rs:615-852` (`process`), `search.rs:854` (`deepen`), `search.rs:1326-1425` (`fetch_successors` at 1326-1369, `fetch_successors_mode` at 1373-1425). O44 deep W6/W7 stretch uses the same pair-lookahead/process files (`lookahead.rs:2452-2953`, `3063-4300`, `search.rs:615-852`).
- **Expected effect:** O38a is expected to deliver 2-5% on W6/W7 pair cases. O38b hypotheses are stretch and must clear the gates above; midpoint assumes O38a+O39 only (`b_c2_w7_odd_t1` 5%, W6 startup 5%, W7 deep 8-9%); stretch assumes W7 relocation reaches 13% total on `b_c2_w7_odd_t1` and the W6 prototype reaches 11% total on both W6 startup cases. A prototype that passes the 10% minimum gate but misses the 13%/11% stretch levels unlocks integration but not the full stretch path.
- **Effort:** Medium for O38a; medium-high for O38b (width-specific table construction/BFS successor changes), only if prototype gates pass.
- **Risks/traps:** Keep `PairTables::prebuild_all` capped at W<=5; guard `fac_wrap_len` with `mask != 0`; `u8` 256-wrap decode; preserve the one-node dynamic work pickup (`cursor.fetch_add(1, Ordering::Relaxed)` at `search.rs:2234`, called `schedule(dynamic,1)` in `AGENTS.md`); W7 relocation must be `width == 7` only and preserve BFS results; do not repeat the rejected runtime W6 bucket-mask cache; memory increase modest (<1 MiB).
- **Acceptance (track):** O38a-only floor: >=2% wall reduction on each of `c_c7_w6_odd_t1`, `c_c8_w6_odd_t1`, `c_2c7_w6_even_t1`, and `b_c6_w7_even_t4` after 3 interleaved rounds, or revert O38a. O38a+O39 combined midpoint (includes O39's 2-4% share and W4/W5 cases): `b_c2_w7_odd_t1` >=5%, `b_c3_w6_even_t1`/`b_2c5_w6_odd_t1` >=5%, `b_c3_w7_odd_t4` >=5%, `b_c4_w7_odd_t4`/`b_c6_w7_even_t4` >=8%, `c_c7_w7_even_t4` >=9%, `c_c7_w6_odd_t1`/`c_c8_w6_odd_t1`/`c_2c7_w6_even_t1` >=8%, `c_c10_w4_even_t4` >=4%, `c_c10_w5_even_t4` >=3%, `lc_c7_w7_even_t4` >=9%, `lc_c8_w6_odd_t1` >=8%, `lc_c10_w5_even_t4` >=2%, `n_c6_w7_c18_t1` >=10%, `n_c4_w7_d1_t1`/`n_c4_w7_d2_t1` >=6%; `la-verify` clean. Stretch thresholds (needed for short-b/c/long-c ideal paths, with deep W6/W7 stretch supplied by O44): `b_c2_w7_odd_t1` >=13%, `b_c3_w6_even_t1` and `b_2c5_w6_odd_t1` both >=11% total, `b_c4_w7_odd_t4`/`b_c6_w7_even_t4` >=9%, `c_c7_w7_even_t4` >=15%, `c_c7_w6_odd_t1`/`c_c8_w6_odd_t1` >=14%, `c_2c7_w6_even_t1` >=14%, `c_c10_w4_even_t4` >=5%, `c_c10_w5_even_t4` >=5%, `lc_c7_w7_even_t4` >=11%, `lc_c8_w6_odd_t1` >=10%. These gates cover the O38a/O39 factors; O44's deep stretch gates are listed in O44, and Section 7's Stage-2 exit treats O38b and O44 as pass-or-drop.
- **Revert:** any W6/W7 state/table change that fails parity, any O38b prototype below its >=10% gate, or a relocation that regresses `b_c2_w7_odd_t1` (must improve) or any deep W7/W6 case >1%, or BFS-only W7 cases >1%.

### O39 - Queue, visit, and process-path overhead reduction (Stage 2, cross-cutting pair-heavy groups)

- **Mechanism:** Optimize production hot paths: `process` (`search.rs:615-852`), `deepen_single_mode` (`search.rs:2145-2204`), `is_visited_with_prefix` (`queue.rs:516-541`), `same_state_with_path`/`same_state_flipped_with_path` (`queue.rs:466-513`), and queue accessors (`queue.rs:200-226`, already inline). Concrete first steps: profile and hoist repeated base-index arithmetic at call sites of `Queue::row`/`parent`/`parent_offset`; in `is_visited_with_prefix`, keep `same_state_with_path` for all modes (it is required) and hoist the existing `self.symmetry == SYM_ASYM` flip check (`queue.rs:532-534`) or test const-generic mode dispatch for `SYM_ASYM`/`SYM_ODD`/`SYM_EVEN`/`SYM_GUTTER`; reduce repeated full path reconstruction in `process`, `deepen_single_mode`, and `depth_first_core` (`search.rs:2539-2842`) by reusing the existing path workspace where valid. If a bounded path cache is attempted, specify its fixed storage and drop it unless profile counters show repeated parent walks; keep visited/hash semantics and scheduling unchanged. Do not edit test-only `same_state`/`same_state_flipped` (`queue.rs:543-583`).
- **Files/functions:** `search.rs:615-852`, `search.rs:2145-2204`, `search.rs:2539-2842`; `queue.rs:200-226`, `queue.rs:466-541`.
- **Expected effect:** `process` + visited + deepen are 15-25% of W6 pair instruction mixes; a 15-20% cut yields 2-5% on pair-heavy cases (including W4/W5 queue/process overhead). Plan assigns O39 a 2-4% share within the combined O38+O39 factors in Section 6.
- **Effort:** Medium; mostly safe indexing/layout changes but semantic risk in visited hashing and symmetry paths.
- **Risks/traps:** Exhaustive parity and exact visited-set membership must not change; branch/symmetry handling is delicate; do not alter the one-node dynamic pickup (`search.rs:2234`) or early-exit behavior; avoid large path caches that increase RSS.
- **Acceptance (track):** fixed threshold >=2% on each of `c_c7_w7_even_t4`, `c_c8_w6_odd_t1`, `b_c6_w7_even_t4`, `lc_c8_w6_odd_t1`, `c_c10_w4_even_t4`, `c_c10_w5_even_t4`, `lc_c10_w5_even_t4`, `n_c4_w7_d1_t1`, `n_c4_w7_d2_t1`; no visited/parity regression; replay 341/341; memory unchanged. Combined midpoint/stretch gates are listed in O38; O39's stretch shares are combined totals with any O38a contribution: `c_c10_w4_even_t4` >=5% total, `c_c10_w5_even_t4` >=5% total. O39's fixed >=2% floor also applies to `n_c4_w7_d1_t1`/`n_c4_w7_d2_t1`; the 6% target is the combined O38a+O39 midpoint only, not an additional O39-only 6%.
- **Revert:** any parity or symmetry test failure, or if gains do not reproduce under the Section 7 round rule (3 interleaved rounds for >=2% gains; 5 for <2%).

### O40 - Worker-persistent hybrid split switch (Stage 1, fair non_default)

- **Mechanism:** Add a per-worker `hybrid_use_split: bool` (in `WorkerScratch` at `lookahead.rs:1214-1232`, initialized false). In `look_ahead_depth3_uncached` hybrid case 2 (`lookahead.rs:1646-1723`), if the flag is set, skip the cone call and use split directly. On the first `-1` budget overflow, set the flag. Optionally require 2 overflows before switching if other hybrid workloads show cone wins after one expensive candidate; measure both. Keep pure `cone` and `split` CLI modes unchanged.
- **Expected effect (measured):** `n_c7_w10_hyb_t4` O34+O40 was 1.614s vs baseline repo 2.190s (-26.3%, first run) and 1.607s vs baseline repo 2.056s (-21.8%, second run); against O34-only 2.192s in the second run the isolated switch effect is -26.7%; with O34 split path pure split is 1.280s, so O36 improvements compound. Stage-1 cumulative `non_default` with O34+O35+O40 is ~0.500 (per-case measured provisional factors); adding O38a+O39/O36 plan factors gives ~0.478. Without O35, fallback with O38a+O39/O40/O36 split-share factors is ~0.502 (see Section 6).
- **Files/functions:** `lookahead.rs:1214-1232` (`WorkerScratch`), `lookahead.rs:1646-1723` (hybrid case 2 inside `look_ahead_depth3_uncached` at `1572-1783`), hybrid replay fixture `lookahead-hybrid-c4-w6`.
- **Effort:** Small code change; moderate validation on hybrid fixtures.
- **Risks/traps:** Other hybrid workloads could have one early expensive candidate followed by cheap cone candidates; one-overflow switch may be too aggressive. Validate `lookahead-hybrid-c4-w6` fixture (budget 32) and compare outputs; parity is unchanged because both methods compute the same result. Do not change budget parsing or pure mode dispatch.
- **Acceptance (track):** `n_c7_w10_hyb_t4` improves >=15%; no regression on hybrid replay fixture; `la-verify` clean. Stage-1 cumulative gate with O34+O35+O40 (when O35 approved): fair `non_default` <=0.501 raw proxy pending the provisional c18 repeat, target <=0.500; without O35, Stage-1 is ~0.525 (see O35 and Stage 1 exit in Section 7).
- **Revert:** if any hybrid case regresses >1%, or `n_c7_w10_hyb_t4` misses the >=15% acceptance gain (unless a written waiver justifies a smaller positive gain), or the one-overflow threshold hurts other fixture timings; try a two-overflow threshold before abandoning the track.

### O41 - W=12 split cache size 22 (optional micro-track)

- **Mechanism:** Raise default W12 split cache bits from 21 to 22 in `params.rs:185-191` and update the adjacent W12 comment (`params.rs:181-184`, currently `W = 12 -> 21` (576 MB, matching old 22-bit collision rate at half RSS)) to the new default/rationale.
- **Expected effect:** neutral on short `a_c7_w12_spl` (1.126s vs 1.125s); ~3% faster on one 2-round `ld_c5_w12_spl_t4` stop-5 probe (provisional P; repeat with >=5 rounds before acceptance). Adds ~576 MiB (603,979,776 bytes, ~604 million bytes) total across both halves (`2^22 * 288 B` vs `2^21 * 288 B`); repository logs use MiB labelled MB.
- **Files/functions:** `params.rs:181-191`.
- **Effort:** Tiny config change.
- **Risks/traps:** W12 case peaks are roughly 300-410 MB in the current short E3 logs (Wave 5 short run 385-661 MB), about 661 MB in long `la_c7_w12_spl` logs, and 1058/1149 MB in fair W12 logs (`f_c7_w12_even_t1`/`f_c5_w12_even_t1`); +576 MiB (~604 million bytes) is about 50-54% of the largest fair peaks and 1.4-1.9x the current short peaks, clearly triggering the >10% case-RSS written-justification rule; requires the full 5-round `--long` >=2% win and explicit exception, else reject. Do not change W10/11 bits (see O42).
- **Acceptance (track):** full 5-round `--long` improvement >=2% on `ld_c5_w12_spl_t4` (5 rounds chosen as an explicit stricter check for this optional memory-expensive config; Section 7's minimum at >=2% is 3 rounds), no regression on short W12 (`a_c7_w12_spl`/`a_c8_w12_spl`), fair W12 (`f_c7_w12_even_t1`/`f_c5_w12_even_t1`), or long W12 (`la_c7_w12_spl`/`la_c8_w12_spl`), written memory-exception approval, replay unchanged; if it fails, keep 21.
- **Revert:** otherwise keep default 21.

### O42 - W=10 split cache bits 18/20 (evaluated and rejected; documented track)

- **Mechanism (tested):** Change W10 split cache bits from 19 to 18 or 20.
- **Files/functions:** `params.rs:185-191`.
- **Expected effect (measured refutation):** on `a_c7_w10_fac` stop-4, bits 18 = 1.452s equal to 19 = 1.452s; bits 20 = 1.591s (9.6% slower); on `ld_c4_w10_spl_t4` stop-12, bits 20 = 1.199s and 21 = 1.338s vs 19 = 1.123s (6.8%/19.2% slower). W11 was not probed; do not extrapolate a W11 change.
- **Effort:** tiny, but no win.
- **Risks/traps:** Larger split caches increase TLB/page-fault cost and RSS; smaller ones may raise collisions on long searches; W11 behavior unknown.
- **Acceptance (revisit only):** require >=3-round win on W10 and W11 probes and no short-run regression; otherwise keep 19.
- **Revert:** not implemented; keep 19.

### O43 - W=8 pair-path fallback if O35 is rejected (conditional, unplanned detail)

- **Mechanism:** Only if O35 is rejected by fair-suite policy or reverted for a track-gate/parity/c/6 regression failure, evaluate optimizing the W8 pair-auto path (pair-table lookup/lookahead work, including a mask-based W8 pair-table elimination prototype) to recover the single-threaded W8 non-default gains without changing auto table mode. This is a fallback scope, not an authorized implementation; prototype against `n_c5_w8_d2_t1` and `n_c5_w8_c18_t1` and `f_c5_w8_odd_t1`. Arithmetic: with the O36 hybrid 0.96 gate passing, fallback is ~0.502 without W8 pair changes; if the O36 hybrid gate fails, fallback becomes ~0.506. A uniform >=3.5% reduction on each W8 case gives <=0.500 in both branches (worst case 0.506*(0.965)^(2/6) ≈ 0.500), so the keep floor is >=3.5% on both cases regardless of the O36 hybrid gate; the >=10% per-case target is a comparable replacement for O35's gain, not the arithmetic minimum.
- **Files/functions:** `lookahead.rs` pair lookahead (`2274-4299`), depth-2 and cache wrappers (`1431-1567`, `1786-1847`, `1854-1989`), `tables.rs` pair table helpers (`1423-1590`) and W8 half-mask/Kronecker helpers (`583-775`); no auto-policy changes (`params.rs` is not touched by O43).
- **Expected effect:** unproven; if successful, replaces O35's ~10-14% gain on `non_default` W8 cases; if unsuccessful, `non_default` stays ~0.502 with O38a+O39/O40/O36 split-share factors and misses the 0.500 ideal but meets 0.526 under midpoint factors.
- **Effort:** high and unplanned; only pursued if O35 rejected.
- **Risks/traps:** Wave 5 pair-table experiments (W6 bucket-mask cache, level-wide projection) regressed; W8 pair path is already specialized; do not repeat rejected runtime cache designs.
- **Acceptance:** prototype first; keep floor >=3.5% on both `n_c5_w8_d2_t1` and `n_c5_w8_c18_t1` (worst-case fallback <=0.500), stretch/replacement target >=10% on both matching O35; no regression >2% on both odd/even `c/6 w8 -t 1` probes (unconditionally, whether or not they triggered fallback), and no regression on `f_c5_w8_odd_t1` or `b_c5_w8_odd_t4`; `la-verify` clean (including W8 pair/t1 cases), replay 341/341 after any documented fixture update, SAFETY/dmp/portability gates from Section 7 apply.
- **Revert:** abandon if prototype fails the >=3.5% keep floor on either case, regresses a guarded case or the `c/6 w8 -t 1` probes >2%, or fails parity/`la-verify`/replay; 10% is a stretch target, not the revert threshold.

### O44 - Deep W6/W7 pair-kernel and process stretch (Stage 2, experiment-gated)

- **Mechanism:** A separate stretch track for deep W6/W7 cases; it is not assumed in midpoint factors. Hypotheses, each prototyped and kept only if its own >=2% gate passes (>=1.1% with 5 rounds for short-b deep cases):
  1. Fuse the first-candidate `look_ahead_fast_pair_w` setup path with the post-setup `look_ahead_pair_built1_w` loop instead of duplicating the depth-3 loop (profile: first-candidate path is 46% of `c_c7_w6_odd_t1` instructions vs 16% built1).
  2. Hoist invariant W7 `p_l`/`p_h` and bucket-mask state out of r11 bit loops in `kronecker_bkmask_w7`/pair callers; avoid per-candidate recomputation of constants. (Compact per-width i13 mask storage is already committed in O38a and is not part of O44's incremental gain.)
  3. Pair-process refinements beyond O39: reduce repeated `t23_masks_pair`/`list12_filt_u8` rebuild work per level where a level is re-entered with the same row triple, using bounded fixed storage and no new dense/runtime bucket-mask cache; drop if it cannot clear parity or if it resembles rejected W6 bucket-mask cache or level-wide projection.
- **Files/functions:** `lookahead.rs:2274-2953`, `lookahead.rs:3063-4300`, `lookahead.rs:1009-1105`, `search.rs:615-852`, `tables.rs:583-775`/`1423`/`1502` read-only helpers; no new dense caches.
- **Expected effect:** unlocks the deep W6/W7 stretch path: incremental >=6.6% on `c_c7_w7_even_t4` (total 0.91*0.934=0.850 -> 15%), >=6.6% on `c_c7_w6_odd_t1`/`c_c8_w6_odd_t1`/`c_2c7_w6_even_t1` (total 0.92*0.934=0.859 ~14%), >=1.1% on `b_c4_w7_odd_t4`/`b_c6_w7_even_t4` (total 0.92*0.989=0.910, 9%), and >=2.2% on `lc_c7_w7_even_t4`/`lc_c8_w6_odd_t1` (total 0.91*0.978=0.890, 11%; 0.92*0.978=0.900, 10%) on top of O38a+O39 midpoint. Combined stretch factors in Section 6 assume these unlocks; without them those factors are not claimed.
- **Effort:** Medium-high, exploratory.
- **Risks/traps:** Same parity/watermark/wrap-decode traps as O38/O39; must not reintroduce rejected runtime W6 bucket-mask cache, lazy ext33, or level-wide projections; bounded storage only; if the O44 incremental gates are missed, drop O44: short-c/long-c stay at midpoint and miss 0.500; short-b with O38b startup stretch but without O44's short-b deep gain lands at ~0.487 log / ~0.501 table, missing 0.500 under the conservative table anchor; minimum remains met if O38a+O39 deliver.
- **Acceptance (track):** incremental measured with and without O44 on the same completed Stage-2 candidate build (including any accepted O38b) so O38b gains are not attributed to O44: `c_c7_w7_even_t4` >=6.6%, `c_c7_w6_odd_t1`/`c_c8_w6_odd_t1`/`c_2c7_w6_even_t1` >=6.6%, `b_c4_w7_odd_t4`/`b_c6_w7_even_t4` >=1.1% (5-round rule for <2%), `lc_c7_w7_even_t4`/`lc_c8_w6_odd_t1` >=2.2%; any sub-change that fails its own >=2% gate (>=1.1% with 5 rounds for short-b deep) is reverted; `la-verify` and parity clean; RSS unchanged.
- **Revert:** any parity failure or if incremental gain thresholds are not met; drop the unlock and mark the affected ideal paths unmet (short-c/long-c midpoint; short-b ~0.501 table with O38b startup stretch).

## 5. Experiment Log

All prototypes were built from a source copy at `/tmp/qfind-w6-exp` (with the current Wave 5 tree) and compared against the baseline release binary at `rust/app/target/release/qfind` and C binary `./qfind`. No prototype source, target directory, callgrind output, or named experiment helper (`quick_bench*.py`, `parse_annotate.py`) remains in the repository or `/tmp`; the commands below are historical. Every timing run was single-process interleaved (no other CPU-heavy jobs).

Disposable helpers used below were removed after the experiments and are historical, so the commands cannot be rerun without recreating them: `/tmp/quick_bench.py <rounds> <stop_deepens> "<case args>" "<label>::<extra args>" ...` ran the repo binary with variants and printed median/min/max/IQR; `/tmp/quick_bench2.py <rounds> <stop_deepens> "<case args>" <label>|<binary>|<ENV=VALUE;...>[|<extra args>] ...` stops a run after `stop_deepens` `Queue full` lines (0 means full run). Critical numbers and outcomes are recorded in this document rather than relying on those files. `$BASE` is the baseline repo binary and `$EXP` is the experimental binary, exported before E3/E4 commands. Builds in the copy must run with working directory `/tmp/qfind-w6-exp` so `.cargo/config.toml` (`target-cpu=native`) is discovered.

### E0 - Baseline re-run and parsing

All benchmark-suite commands below run from the repository root `/home/youyang/code/ca/qfind-rs`; E3's copy setup also runs from the repository root, and only the `cargo build` in E3 runs with working directory `/tmp/qfind-w6-exp` as shown. Commands:

```bash
./tools/bench_classes.sh --rounds 5 --class a 2>&1 | tee /tmp/bench_w6_baseline_short_a.log
./tools/bench_classes.sh --rounds 5 --class b 2>&1 | tee /tmp/bench_w6_baseline_short_b.log
```

Results: short (a) group `0.514x` (5 cases), short (b) group `0.539x` (7 cases). Existing Wave 5 logs used for short (c)/(d), long, fair. Startup timings in 2.3 came from a one-off Python subprocess timer: 9 interleaved rounds per case/bin, `time.perf_counter()` from process start to the `Starting search` line and to process exit.

### E1 - W=8 auto-factored table mode (configuration probe)

Command:

```bash
python3 /tmp/quick_bench.py 3 0 "-r B3/S23 -v c/5 -w 8 -s odd -f 1 -t 1" \
  "pair_auto::" "factored::--tables factored"
```

Result (`/tmp/w6_exp_w8_auto.log`, 3 rounds, full search):

| Variant | Median | Min/Max | IQR | Relative |
|---|---:|---:|---:|---:|
| pair auto | 3.934s | 3.932/3.940 | 0.008 | 1.000 |
| factored | 2.965s | 2.959/3.018 | 0.059 | 0.754 |

Additional W=8 probes (2 rounds, provisional; repeat with >=3 rounds before acceptance):

- `n_c5_w8_d2_t1` (depth 2): pair auto 3.522s -> factored 3.152s (10.5% faster; `/tmp/w6_exp_w8_d2.log`).
- `n_c5_w8_c18_t1` (`-c 18`): pair auto 5.188s -> factored 4.558s (12.1% faster; `/tmp/w6_exp_w8_c18.log`).
- `b_c5_w8_odd_t4`: already auto-factored at t4; unchanged.
- Parity: pair/factored outputs for `f_c5_w8_odd_t1` both report 0 spaceships found with the same final board; fixture stdout differs in the `Lookup tables:` line and trace lines for the two valid search fixtures (`regress-01-c5-w8-odd`, `trap-150-r`). Updating help text also changes `cli-help` and `err-no-args`.

Conclusion: **supported as an auto-selection change, conditional on fair-suite policy sign-off**. Ship as O35; update the affected fixtures in the implementation goal.

### E2 - Split cache-size probes

Commands and saved logs:

```bash
python3 /tmp/quick_bench.py 3 4 "-r B3/S23 -v c/7 -w 10 -s odd -t 4 -q 10 -h 10" \
  "b18::--split-cache-bits 18" "b19::--split-cache-bits 19" "b20::--split-cache-bits 20"
python3 /tmp/quick_bench.py 3 3 "-r B3/S23 -v c/7 -w 12 -s even -t 4 -q 10 -h 10" \
  "b20::--split-cache-bits 20" "b21::--split-cache-bits 21" "b22::--split-cache-bits 22"
python3 /tmp/quick_bench.py 3 12 "-r B3/S23 -v c/4 -w 10 -s odd -t 4 --tables factored --lookahead-method split -q 12 -h 12" \
  "b19::--split-cache-bits 19" "b20::--split-cache-bits 20" "b21::--split-cache-bits 21"
```

Results:

| Probe | Variant | Median | IQR |
|---|---|---:|---:|
| `a_c7_w10_fac` stop-4 (`/tmp/w6_exp_bits_w10.log`) | bits 18 | 1.452s | 0.088 |
| | bits 19 | 1.452s | 0.043 |
| | bits 20 | 1.591s | 0.082 |
| `a_c7_w12_spl` stop-3 (`/tmp/w6_exp_bits_w12.log`) | bits 20 | 1.208s | 0.157 |
| | bits 21 | 1.126s | 0.003 |
| | bits 22 | 1.125s | 0.087 |
| `ld_c4_w10_spl_t4` stop-12 (`/tmp/w6_exp_bits_ldc4.log`) | bits 19 | 1.123s | 0.191 |
| | bits 20 | 1.199s | 0.025 |
| | bits 21 | 1.338s | 0.005 |

Earlier 2-round probe on `ld_c5_w12_spl_t4` stop-5 showed bits 22 about 3% faster than 21; short W12 is neutral. No W11 split-cache probe was run; W11 has no measured conclusion and must not be extrapolated. RSS was not separately instrumented in these probes; cache memory is `2^bits * 144 B` per half, or `2^bits * 288 B` total across both halves, so 22 bits adds 576 MiB (603,979,776 bytes) versus 21 bits; repository logs label MiB as MB.

Conclusion: **mixed/refuted for W10**; **optional marginal for W12 bits 22**; W11 untested. Do not include bits 18/20 in the main plan; keep O41 optional and O42 rejected.

### E3 - Prototype O34 + hybrid persistent switch (code experiment)

Disposable copy setup and builds (run builds with working directory `/tmp/qfind-w6-exp`):

```bash
rm -rf /tmp/qfind-w6-exp && mkdir -p /tmp/qfind-w6-exp/rust /tmp/qfind-w6-exp/.cargo /tmp/qfind-w6-exp/tools
cp -a .cargo/config.toml /tmp/qfind-w6-exp/.cargo/
cp -a rust/app /tmp/qfind-w6-exp/rust/app && rm -rf /tmp/qfind-w6-exp/rust/app/target
cp -a rust/qfind-pure-rs /tmp/qfind-w6-exp/rust/ && rm -rf /tmp/qfind-w6-exp/rust/qfind-pure-rs/target
cp -a tools/bench_classes.sh /tmp/qfind-w6-exp/tools/
# patches applied only in /tmp copy: sys.rs AlignedBuf struct, lookahead.rs split hot path,
# WorkerScratch hybrid_use_split, optional env toggles (QEXP_TOGGLES bit1=A1, bit2=A2,
# bit8=hybrid persistent; parsed once from env at first use); then from /tmp/qfind-w6-exp:
cd /tmp/qfind-w6-exp
PATH="$HOME/.cargo/bin:$PATH" CARGO_BUILD_JOBS=1 \
  cargo build --manifest-path /tmp/qfind-w6-exp/rust/app/Cargo.toml \
  --release --target-dir /tmp/qfind-exp2-target
```

Profiling-only builds (`/tmp/qfind-prof-target`, `/tmp/qfind-prof-generic`) used `CARGO_PROFILE_RELEASE_DEBUG=1 CARGO_PROFILE_RELEASE_STRIP=false` and `QEXP_STOP_DEEPENS` to stop after N deepenings. A representative callgrind command was `QEXP_STOP_DEEPENS=4 valgrind --tool=callgrind --callgrind-out-file=/tmp/cg_probe.out /tmp/qfind-prof-target/release/qfind -r B3/S23 -v c/6 -w 10 -s odd -t 1 -q 10 -h 10`; host `-t 4` runs under valgrind hit unsupported target instructions on this host, so profile runs used `-t 1` where needed. Disposable outputs were removed.

Key A/B timings (baseline repo binary vs experimental `/tmp/qfind-exp2-target/release/qfind` with O34 enabled; rounds shown; `quick_bench2.py` alternates order). `ld_c4_w10_spl_t4` stop-12, `ld_c5_w11_fac_t4` stop-7, `ld_c5_w12_spl_t4` stop-5, and `ld_c6_w10_fac_t4` stop-7 use the official long-suite stop rules; other stop counts match their listed probes:

| Case (stop) | Baseline median (IQR) | Experimental median (IQR) | Change |
|---|---:|---:|---:|
| `m_c5_w8_fac_t4` (full, 5 rounds) | 0.970s (0.006) | 0.929s (0.005) | -4.2% |
| `f_c5_w8_odd_t1 --tables factored` (full, 3 rounds) | 2.954s (0.033) | 2.852s (0.037) | -3.5% |
| `m_c5_w8_auto_t4` (full, 4 rounds) | 0.993s (0.174) | 0.939s (0.025) | -5.4% |
| `a_c7_w10_fac` stop-4 (3 rounds) | 1.542s (0.098) | 1.315s (0.099) | -14.7% |
| `a_c8_w10_fac` stop-4 (3 rounds) | 1.632s (0.153) | 1.351s (0.051) | -17.2% |
| `a_c7_w11_fac` stop-2 (3 rounds) | 0.123s (0.040) | 0.111s (0.005) | -9.9% |
| `a_c7_w12_spl` stop-3 (3 rounds) | 1.138s (0.082) | 0.957s (0.028) | -15.9% |
| `ld_c5_w12_spl_t4` stop-5 (2 rounds, provisional) | 6.922s (0.065) | 6.193s (0.002) | -10.5% |
| `ld_c4_w10_spl_t4` stop-12 (3 rounds) | 1.119s (0.013) | 1.092s (0.010) | -2.4% |
| `ld_c5_w11_fac_t4` stop-7 (4 rounds) | 3.153s (0.019) | 3.079s (0.206) | -2.4% |
| `ld_c6_w10_fac_t4` stop-7 (2 rounds, provisional) | 5.828s (0.004) | 5.620s (0.007) | -3.6% |
| `n_c5_w8_d2_t1` full (3 rounds) | 3.525s (0.021, auto) | 3.061s (0.010, factored+O34) | -13.2% |
| `n_c5_w8_c18_t1` full (2 rounds, provisional) | 5.203s (0.065, auto) | 4.477s (0.052, factored+O34) | -14.0% |

Interleaved per-case probes exist for four short-a cases (`a_c7_w10_fac`, `a_c8_w10_fac`, `a_c7_w11_fac`, `a_c7_w12_spl`). The fifth case, `a_c8_w12_spl`, was not run as an interleaved probe; the 0.439 conservative proxy assumes a 15% reduction for it based on the W12 split pattern, and that assumption must be measured before acceptance. Full short-a suite with the prototype (`./tools/bench_classes.sh --rounds 3 --class a --rust-bin /tmp/qfind-exp2-target/release/qfind`, log `/tmp/bench_w6_exp_short_a.log`):

| Case | C median (IQR) | Rust exp median (IQR) | Delta | Peak MB (C/R) | Check |
|---|---:|---:|---:|---:|---|
| `a_c7_w10_fac` | 3.07s (0.05) | 1.25s (0.07) | -59.3% | 12/162 | fixed 4 deep |
| `a_c7_w11_fac` | 0.29s (0.03) | 0.11s (0.01) | -61.4% | 15/116 | fixed 2 deep |
| `a_c7_w12_spl` | 2.18s (0.05) | 0.92s (0.14) | -57.7% | 788/407 | fixed 3 deep |
| `a_c8_w10_fac` | 2.92s (0.19) | 1.32s (0.12) | -54.8% | 12/155 | fixed 4 deep |
| `a_c8_w12_spl` | 2.13s (0.14) | 0.94s (0.05) | -55.9% | 554/299 | fixed 3 deep |
| **Group (a)** | | | **0.421x** | | |

Peak MB columns are C/R; prose comparisons to the Wave 5 Rust baseline (407/299 MB) are from the earlier Wave 5 Rust runs, not the C column. This suite result is a 3-round prototype run against the same C binary, not an interleaved baseline-vs-prototype run; baseline short-a log was 0.514x and interleaved per-case probes showed smaller gains (9.9-17.2%). Treat 0.421x as an observed cross-run ratio-to-C and use the interleaved proxy 0.439 log anchor (0.472 derived table anchor) in plan accounting. Peak RSS stayed within baseline values on the same cases (e.g., `a_c7_w12_spl` 407 MB baseline and prototype; `a_c8_w12_spl` 301 vs 299 MB). No other full suite was benchmarked with the prototype; RSS was not instrumented in the stop-limited quick-bench probes; the involved changes do not allocate new large buffers.

Hybrid experiment (worker-persistent switch, toggle bit 8), run from repository root after exporting `BASE` and `EXP`:

```bash
cd /home/youyang/code/ca/qfind-rs
BASE=rust/app/target/release/qfind
EXP=/tmp/qfind-exp2-target/release/qfind
python3 /tmp/quick_bench2.py 3 4 \
  "-r B3/S23 -v c/7 -w 10 -s odd -t 4 -q 10 -h 10 --lookahead-method hybrid" \
  "base|$BASE|" "exp8|$EXP|QEXP_TOGGLES=8" "exp_split|$EXP||--lookahead-method split"
```

Results (first run): base 2.190s (0.244), exp8 (O34+O40) 1.614s (0.093) = -26.3% vs baseline, exp_split 1.280s (0.064). Second run: baseline repo 2.056s (0.165), O34 prototype with toggles off (`expAB_t0`) 2.192s (0.040), O34 + hybrid switch (`expAB_hyb`) 1.607s (0.115) = -21.8% vs baseline repo and -26.7% vs O34-only (isolated switch effect); pure split on the O34 experimental binary was 1.280s earlier.

Correctness checks for experiment binary:

- Output diff against baseline on `c/4 w6 even -f1 -t1` (hybrid budget 32, split bits 14), `c/4 w6 even --tables factored`, and `c/5 w8 odd --tables factored`: no differences in final board/results (only stripped timestamps/elapsed in the comparison).
- `la-verify` smoke (experimental release binary built with `--features la-verify`, `timeout 5s`, clean exit codes 0 or 124; any other status is a mismatch — release `panic=abort` makes assertion failures exit 134, debug unwind exits 101): hybrid W6 fixture rc 0; hybrid W10 (`--lookahead-method hybrid`, toggle 8) rc 124; factored W8 rc 124; split W12 rc 124; factored W11 rc 124. Pair W6/W7 and split W11 were not in this smoke set; Section 7 adds them because O38/O34 touch those paths.

Conclusion: **O34 and O40 supported**; keep both, subject to repeating provisional 2-round probes and adding the expanded smoke matrix.

### E4 - Factored micro-optimizations A1/A2 (refuted/tentative)

Toggle experiment in the same disposable copy (run from repository root):

```bash
EXP=/tmp/qfind-exp2-target/release/qfind
python3 /tmp/quick_bench2.py 3 0 "-r B3/S23 -v c/5 -w 8 -s odd -f 1 -t 1 --tables factored" \
  "exp0|$EXP|QEXP_TOGGLES=0" "A1|$EXP|QEXP_TOGGLES=1" "A2|$EXP|QEXP_TOGGLES=2" "A12|$EXP|QEXP_TOGGLES=3"
```

Results (3 rounds, medians/IQR):

| Variant | Median | IQR | Relative |
|---|---:|---:|---:|
| exp0 | 2.994s | 0.025 | 1.000 |
| A1 (remove wrapper early-out, early list check) | 3.103s | 0.075 | 1.037 |
| A2 (zero-copy `decode_rows_into_w`) | 2.942s | 0.044 | 0.983 |
| A1+A2 | 3.058s | 0.023 | 1.022 |

Conclusion: **A1 rejected**; **A2 tentative** (~1.7%, below the 2% conclusive threshold) and must be repeated before it is counted in O37. The per-call toggle branch was also active in exp0/A2, so the true A2 gain may be slightly higher than 1.7%, but it is not a primary lever.

### E5 - Profiling basis

- Callgrind runs were collected under `/tmp/cg_*.out` and annotated source under `/tmp/cg_*annot.txt`; these disposable outputs were removed after analysis. Key function and line percentages are recorded in Sections 2 and 3.
- Aggregation used `callgrind_annotate --auto=no --threshold=100` for the function self-cost table and `callgrind_annotate --auto=yes` for line-level source attribution, plus a disposable parser removed after the experiments; critical figures are recorded in Sections 2 and 3.
- Host timing variation is visible across sessions (e.g., `m_c5_w8_fac_t4` baseline 0.86s in the fair log vs 0.926-0.994s in repeated runs, up to ~13-18% for several long/fair cases; `ld_c5_w11_fac_t4` base 3.153s stable, experimental 3.079s with one 3.467s outlier). Medians plus IQR are recorded; conclusions with <2% differences are treated as inconclusive, and 2-round probes are marked provisional.

## 6. Expected Path to Targets by Group

Measurement rules:

- **Baseline log** is the printed group ratio from logs in 2.1. The **verified table** anchor is the conservative Wave 5 table from `rust/CHANGES.md` Section 15.2 / Wave 5 outcome.
- **Evidence notes** list only direct measurements/proxies actually run: short (a) has a 3-round prototype suite run against C (0.421x cross-run ratio-to-C) and a derived conservative interleaved proxy averaging 0.439 log anchor (four measured probes plus a stated 15% assumption for the not-interleaved-probed `a_c8_w12_spl`); long-d has a resulting O34-only group ratio of 0.552 (from its per-case factors; provisional for two cases); matched-mt has a resulting O34-only group ratio of 0.543; non-default Stage 1 has a resulting O34+O35+O40 group ratio of ~0.500 (provisional). Other groups have no direct full-suite measurement and stay at baseline in the evidence column, except Short (b), whose evidence cell notes the explicit O34 same-kernel proxy on `b_c5_w8_odd_t4`. No measured claim is made from callgrind percentages alone.
- **Midpoint plan** uses conservative track factors (expected achievable output without O38b/O44/O37/O39 stretch).
- **Stretch / ideal path** adds the explicit stretch gates needed to reach <=0.500 for groups whose midpoint is above 0.500.

Midpoint plan assumptions (case multipliers relative to baseline unless already measured; `P` = provisional 2-round factor requiring repeat):

- **O34 measured factors:** short-a interleaved proxy group 0.439 log anchor (0.472 table-anchor derived); long-d `ld_c4_w10_spl_t4` 0.976, `ld_c5_w11_fac_t4` 0.977, `ld_c5_w12_spl_t4` 0.895 (P), `ld_c6_w10_fac_t4` 0.964 (P); matched-mt `m_c5_w8_fac_t4` 0.958, `m_c5_w8_auto_t4` 0.946; W8 non-default `n_c5_w8_d2_t1` 3.061/3.525 = 0.868 (O34+O35), `n_c5_w8_c18_t1` 4.477/5.203 = 0.860 (O34+O35, P); hybrid `n_c7_w10_hyb_t4` 1.607/2.056 = 0.782 (O34+O40).
- **O34 same-kernel proxy for short-b W8:** `b_c5_w8_odd_t4` gets 0.958 from O34 (measured on `m_c5_w8_fac_t4` t4 factored; explicit proxy, not directly measured) and 0.92 from O37a (below).
- **O37 plan:** first record the calibration mode on `ld_c5_w11_fac_t4`/`ld_c6_w10_fac_t4` (disposable logging or auto vs forced `--lookahead-method cone` comparison), then re-record the final auto mode on the final O36+O37b candidate build before gating because both tracks can change the calibration outcome. For each case: if auto selects cone, O37b must deliver the 8% (0.92) factor there; if auto selects split, O36 must meet an >=8% auto-mode gate on that case and the O37b auto-mode factor does not apply (forced-cone gain is reported separately); if neither mode reaches 8% on one factored case, long-d midpoint is ~0.527; on both cases, ~0.538; either triggers re-plan before claiming 0.526. If calibration selects split, the O37b +6% stretch branch is unavailable in auto mode; only O36's 17%-total `ld_c4_w10_spl_t4` stretch branch or an explicit O36 split-gain target remains. Where applicable, additional 8% reduction (0.92) on W8 factored cases (`m_c5_w8_fac_t4`/`m_c5_w8_auto_t4`, `b_c5_w8_odd_t4`) and on W10/11 factored cases (`ld_c5_w11_fac_t4`, `ld_c6_w10_fac_t4`); includes tentative ~1.7% list-decode plus ~6.4% kernel work to prove. Stretch adds a further 6% (0.94) on those two long-d factored cases (≈14% total beyond O34) only in cone mode and can lift W8 factored further if measured; if calibration selects split, O37b stretch is unavailable and only O36's 17%-total `ld_c4_w10_spl_t4` branch remains for long-d 0.500.
- **O36 plan:** additional 6% reduction (0.94) on `ld_c4_w10_spl_t4` and 4% (0.96) on `ld_c5_w12_spl_t4` beyond O34 (midpoint gate). Stretch for long-d ideal if O37b stretch is not used: additional ~11.7% (0.883) on top of the 6% midpoint factor, i.e. ~17% total beyond O34 on `ld_c4_w10_spl_t4` (1 - 0.94*0.883).
- **O38a+O39 midpoint factors (combined):** `b_c2_w7_odd_t1` 0.95; `b_c3_w6_even_t1` 0.95; `b_2c5_w6_odd_t1` 0.95; `b_c3_w7_odd_t4` 0.95; `b_c4_w7_odd_t4` 0.92; `b_c6_w7_even_t4` 0.92; `c_c7_w6_odd_t1` 0.92; `c_2c7_w6_even_t1` 0.92; `c_c7_w7_even_t4` 0.91; `c_c8_w6_odd_t1` 0.92; `c_c10_w4_even_t4` 0.96; `c_c10_w5_even_t4` 0.97; `lc_c7_w7_even_t4` 0.91; `lc_c8_w6_odd_t1` 0.92; `lc_c10_w5_even_t4` 0.98; `n_c4_w7_d1_t1` 0.94; `n_c4_w7_d2_t1` 0.94; `n_c6_w7_c18_t1` 0.90. These assume O38a+O39 deliver 5-10% on W6/W7 cases and 2-4% on W4/W5; W7 startup relocation and W6 mask hypotheses are **not** assumed at midpoint. They must be verified by wall-time prototypes before the factors are accepted.
- **O38b startup stretch factors:** `b_c2_w7_odd_t1` 0.87 (13% total reduction), `b_c3_w6_even_t1`/`b_2c5_w6_odd_t1` 0.89 (11% total each), `b_c3_w7_odd_t4` remains 0.95 from midpoint, no additional stretch assumption.
- **O44/O39 deep stretch factors:** `c_c7_w7_even_t4` 0.85 (15% total), `c_c7_w6_odd_t1`/`c_c8_w6_odd_t1`/`c_2c7_w6_even_t1` 0.86 (14% total each), `b_c4_w7_odd_t4`/`b_c6_w7_even_t4` 0.91 (9% total), `lc_c7_w7_even_t4` 0.89 (11% total), `lc_c8_w6_odd_t1` 0.90 (10% total); O39 combined stretch totals are `c_c10_w4_even_t4` 0.95 (5%) and `c_c10_w5_even_t4` 0.95 (5%); `n_c4_w7_d1_t1`/`n_c4_w7_d2_t1` 0.94 and `n_c6_w7_c18_t1` 0.90 are unchanged from midpoint.
- **O40 measured:** hybrid factor 0.782, with O36 split-miss improvement applied as additional 0.96 in plan total (0.751).
- **O35-rejected fallback factors:** `n_c4_w7_d1_t1`/`n_c4_w7_d2_t1` 0.94 (O38a+O39 combined), `n_c5_w8_d2_t1` 1.0, `n_c5_w8_c18_t1` 1.0, `n_c6_w7_c18_t1` 0.90 (O38a+O39 combined), `n_c7_w10_hyb_t4` 0.751 (O40 0.782 * O36 split-share 0.96).
- **O35:** included in `non_default` stage-1 factors (0.868/0.860) but excluded from `det_t1`. Stage-1 non-default raw proxy is 0.5005 (borderline ideal; 2-round c18 factor provisional P), so the Stage-1 gate is <=0.501 pending repeat, target <=0.500.
- **Untargeted groups:** short (d), long (a), long (b) already meet both targets; no plan gain is claimed.

| Group | Baseline log / table | Evidence notes | Midpoint log anchor | Midpoint table anchor | Stretch / ideal path | Midpoint status (0.526 / 0.500) |
|---|---:|---|---:|---:|---|---|
| Short (a) | 0.514 / 0.553 | 0.421 cross-run suite; conservative interleaved proxy 0.439 | 0.439 | 0.472 | already <=0.500 in proxy | Yes / Yes |
| Short (b) | 0.539 / 0.555 | O34 proxy on `b_c5_w8_odd_t4` only; no full-suite run | 0.502 | 0.517 | O38b startup + O44/O39 deep stretch -> 0.485 log / 0.499 table | Yes / No at midpoint; Yes with stretch |
| Short (c) | 0.560 / 0.560 | no direct run | 0.523 | 0.523 | O44+O39 stretch factors -> 0.497 | Yes (thin margin) / No; Yes with stretch |
| Short (d) | 0.458 / 0.458 | baseline | 0.458 | 0.458 | unchanged | Yes / Yes |
| Long (a) | 0.439 / 0.439 | baseline (not targeted) | 0.439 | 0.439 | unchanged | Yes / Yes |
| Long (b) | 0.404 / 0.404 | baseline (not targeted) | 0.404 | 0.404 | unchanged | Yes / Yes |
| Long (c) | 0.537 / 0.537 | no direct run | 0.503 | 0.503 | O44 stretch factors -> 0.495 | Yes (thin margin) / No; Yes with stretch |
| Long (d) | 0.579 / 0.579 | O34-only proxy 0.552 (two factors provisional P) | 0.516 | 0.516 | O37b extra 6% on each factored case -> 0.500 | Yes / No; Yes with stretch |
| Fair `det_t1` | 0.432 / 0.432 | baseline; O35 excluded for fairness | 0.432 | 0.432 | unchanged (already met) | Yes / Yes |
| Fair `matched_mt` | 0.570 / 0.570 | O34-only proxy 0.543 | 0.499 | 0.499 | O37a 8% target reaches ~0.499; if only A2 1.7%, ~0.534 | Yes / Yes at plan target (borderline) |
| Fair `non_default` | 0.547 / 0.547 | Stage-1 per-case proxy ~0.500 (O34+O35+O40; P) | 0.478 | 0.478 | already <=0.500 with O35+O36/O38; no-O35 fallback ~0.502 (needs O43 for 0.500) | Yes / Yes with O35; fallback min only |

Sensitivity and paths:

- **Short (a):** conservative interleaved proxy 0.439 log (0.472 table-anchored derived) meets both targets; the 0.421 suite run is consistent but cross-run, so both numbers are shown and 5-round interleaved rerun is required before claiming the final margin.
- **Short (b):** midpoint 0.502 log / 0.517 table meets 0.526 minimum, misses 0.500 ideal. Stretch path: O38b reaches the W7 13% and W6 11% startup levels plus O44/O39 deep stretch (b_c4/b_c6 9% total) → 0.485 log / 0.499 table. If O38b fails, table-anchor midpoint stays ~0.517 (still meets minimum if O38a/O39 deliver; if they deliver half, ~0.53 and minimum is at risk). If O38b passes but O44's short-b deep gate (>=1.1%) fails, short-b lands at ~0.487 log / ~0.501 table (ideal missed under the conservative table anchor; log anchor still <=0.500). The `b_c5_w8_odd_t4` O34 proxy is explicit; if O34 does not generalize from `m_c5_w8_fac_t4`, short-b midpoint rises ~0.5%.
- **Short (c):** midpoint 0.523 meets 0.526 with only 0.6% margin and misses ideal. Stretch path needs O44+O39 deep stretch factors (W6/W7 14-15% total; W4/W5 5% via O39) → 0.497. If O44 misses its deep-stretch gates, short c stays near its 0.523 midpoint (minimum met only if O38a+O39 deliver their 8-10% W6/W7 and 2-4% W4/W5 shares; if only half delivers, short c is ~0.54 and misses even the minimum). This is the highest-delivery-risk group; O44's prototype gates are mandatory for the 0.500 ideal, while O38a+O39 guards the minimum.
- **Long (c):** midpoint 0.503 meets 0.526 with ~4.4% margin (`1 - 0.503/0.526`) and misses ideal; O44 stretch factors give 0.495. If O38a/O39 deliver only ~2%, long c stays near 0.526 (minimum borderline); if zero, both targets missed. Track this with the same O38/O39 stage gate.
- **Long (d):** O34-only measured proxy is 0.552 (using the plan's O34 factors; 4.7% short of 0.526 and 9.4% short of 0.500). Midpoint plan reaches 0.516 (O36 6%/4% + O37b 8% additional; minimum met with ~1.9% margin); the W12 4% O36 factor is unproven (if only ~1%, midpoint is ~0.520, still under 0.526). Ideal stretch: O37b must deliver an additional ~6% on each factored W10/11 case beyond its 8% plan (≈14% total beyond O34), giving 0.500; alternatively O36 can deliver ~17% total beyond O34 on `ld_c4_w10_spl_t4` (6% midpoint plus ~11.7% additional). If neither stretch lands, long-d remains ~0.516 (minimum met, ideal missed). The 2-round provisional factors for `ld_c5_w12_spl_t4`/`ld_c6_w10_fac_t4` must be repeated; without the `ld_c5_w12_spl_t4` O34 factor, midpoint would rise to ~0.530 and miss even the minimum.
- **Matched_mt:** O34-only proxy is 0.543 (using -4.2%/-5.4%); it needs ~3.1% more for 0.526 and ~7.9% for 0.500. O37a's 8% plan target (including tentative 1.7% A2; ~6.4% kernel work to prove) reaches ~0.499. If O37a only matches the 1.7% decode gain, matched-mt is ~0.534 and misses even the minimum; kernel work on W8 packed U33/cache behavior is mandatory and must clear its >=2-3% sub-gates.
- **Non-default:** Stage-1 per-case proxy (O34+O35+O40) is ~0.500 (0.5005 raw; borderline ideal) with the 2-round `c18` factor provisional. Midpoint with O35-stage-1 plus O38a+O39 and O36 split-share factors is 0.478 (O37a has no non-default factor; non-default uses O35 for n_c5_w8, O38a+O39 for n_c4/n_c6, and O36 0.96 on hybrid). If O35 is rejected, fallback factors are: `n_c4_w7_d1_t1`/`n_c4_w7_d2_t1` 0.94, `n_c5_w8_d2_t1` 1.0, `n_c5_w8_c18_t1` 1.0, `n_c6_w7_c18_t1` 0.90, `n_c7_w10_hyb_t4` 0.782*0.96=0.751 → group ~0.502 (minimum met with ~4.6% margin, ideal missed by 0.4%). O43's uniform >=3.5% keep floor on both W8 cases gives <=0.500 in both branches, while its >=10% per-case stretch/replacement target is comparable to O35, not the arithmetic minimum.
- **Det_t1 and long a/b:** already meet both targets at baseline (0.432/0.439/0.404). O35's effect on `f_c5_w8_odd_t1` is excluded from `det_t1`; O34 may improve some det_t1 split/factored cases, but no full-suite measurement is claimed.

## 7. Verification and Rollback Rules

For the implementation goal (not this brainstorm):

1. **Per-track microbenchmark before merge:** Run targeted cases with at least 5 interleaved rounds for expected gains under 2% and at least 3 interleaved rounds for expected gains >=2%; compare medians and IQR, not single runs. For 3 rounds the harness IQR is max-min; use it as a spread check. Any 2-round probe recorded in Section 5 and used in Section 6 is provisional (P) and must be repeated to >=3 rounds before final acceptance; any factor used in the 0.516 long-d midpoint that is below 2% uses the 5-round rule.
2. **Full suites per stage:**
   - `./tools/bench_classes.sh --rounds 5 --class all` (short)
   - `./tools/bench_classes.sh --rounds 3 --long`
   - `./tools/bench_classes.sh --rounds 3 --fair`
   - Stage 1 exit: O34/O40 track gates, short (a) <=0.48, and either (a) O35 approved with both own gates (>=12% on d2 and c18), recording cumulative `non_default` (<=0.501 provisional Stage-1 gate pending c18 repeat; >0.501 recorded as provisional cumulative miss and continues to Stage 2; ideal target remains <=0.500) or (b) O35 rejected/reverted for policy/c6/parity/own-gate failure, recorded as the O35-rejected fallback/O43 branch (Stage-1 non-default ~0.525).
   - Stage 2 exit: O38a/O37a/O39 gates; if O35 was rejected/reverted, O43's decision (kept at >=3.5% floor or abandoned with ideal miss recorded) is part of the Stage-2 exit record; O38b and O44 are pass-or-drop (O38b passing the >=10% prototype gate unlocks integration, 13%/11% unlocks startup stretch, drop keeps midpoint on O38a+O39; O44 passing incremental gates unlocks deep stretch; an O44 miss leaves short-c/long-c at midpoint and short-b at ~0.501 table with O38b startup stretch, or ~0.517 if no O38b stretch, with affected ideal paths unmet). Short-b/c/long-c midpoint gates apply for implemented factors; matched_mt binding gate is absolute <=0.526 minimum / <=0.500 ideal after O34+O37a: at measured O34 0.543, O37a 3.2-7.8% records minimum met/midpoint+ideal missed (7.9% already meets 0.500), >=8% reaches midpoint ~0.499; at O34's 3% floor (~0.553), 3.2-4.8% misses minimum (4.9% meets 0.526; conservative >=5% gate; >=9.6% for 0.500). Short-c/long-c minimum is at risk if O38a+O39 miss their midpoint shares.
   - Stage 3 / final exit: re-record final auto calibration mode on the final O36+O37b candidate build before applying gates; require O36/O37b gates, or re-plan if the applicable selected-mode/per-case gate is missed on one/both factored cases (midpoint ~0.527/~0.538). Final gate requires all groups <=0.526 and <=0.500 for every group whose midpoint or stretch ideal path landed (including baseline-met groups and non_default with O35/O43), comparing same-session paired baselines and repeating any provisional factor. For O35, run the fair suite before/after with explicit `--tables pair`/`--tables factored` as needed to isolate matched comparisons; do not use the changed `det_t1` case as fixed-work evidence.
3. **Fair-suite policy gate (O35):** Obtain explicit maintainer sign-off and record it in `rust/DECISIONS.md` or the change description; do not edit `tools/bench_classes.sh`; request a follow-up comment update if accepted. Probe `c/6 w8 -t 1` (odd and even) with 5 interleaved rounds and require no >2% regression. Update `cli-help.stdout`/`err-no-args.stdout` unconditionally for the standalone help correction and, if O35 is adopted, `regress-01-c5-w8-odd.stdout`/`trap-150-r.stdout`, using their fixture arguments; for the two search fixtures verify ship count/max depth and longest-partial RLE block unchanged and diff limited to expected table/trace lines; for the two help fixtures verify only the expected help diff and exit status.
4. **Correctness and safety gates:**
   - `cargo fmt --manifest-path rust/app/Cargo.toml --check`
   - `cargo clippy --manifest-path rust/app/Cargo.toml --all-targets --all-features -- -D warnings` and `cargo clippy --manifest-path rust/qfind-pure-rs/Cargo.toml --all-targets --all-features -- -D warnings`
   - `cargo test --manifest-path rust/app/Cargo.toml --all-targets` (includes trycmd/replay cases)
   - `rust-anything gate rust/qfind-pure-rs`
   - `rust-anything app replay` (must pass `341/341`; update only the documented O35 fixture files with recorded reason)
   - `la-verify` release smoke: first run `mkdir -p /tmp/qfind-rs`; build into an isolated target dir with `cargo build --manifest-path rust/app/Cargo.toml --release --features la-verify --target-dir /tmp/qfind-rs/la-verify-target`; `<bin>` below means `/tmp/qfind-rs/la-verify-target/release/qfind`. Run each with `timeout 5s`; exit 0 or 124 is clean, any other status (e.g., debug 101, release abort 134) is a mismatch. Never overwrite the production `rust/app/target/release/qfind`; after the smoke, run a clean production `cargo build --manifest-path rust/app/Cargo.toml --release` before replay/benchmarks (`<prod-bin>` below means that production binary):
     - pair W6: `timeout 5s <bin> -r B3/S23 -v c/7 -w 6 -s odd -f 1 -t 1`
     - pair W7: `timeout 5s <bin> -r B3/S23 -v c/7 -w 7 -s even -f 1 -t 4`
     - factored W8: `timeout 5s <bin> -r B3/S23 -v c/5 -w 8 -s odd -f 1 -t 1 --tables factored`
     - factored W10/W11: `timeout 5s <bin> -r B3/S23 -v c/6 -w 10 -s odd -f 1 -t 1` and `timeout 5s <bin> -r B3/S23 -v c/5 -w 11 -s even -f 1 -t 1`
     - W8 pair t1 (needed for O43): `timeout 5s <bin> -r B3/S23 -v c/5 -w 8 -s odd -f 1 -t 1 --tables pair` and the same with `-s even`
     - split W10: `timeout 5s <bin> -r B3/S23 -v c/7 -w 10 -s odd -t 1 -q 10 -h 10`
     - split W11: `timeout 5s <bin> -r B3/S23 -v c/7 -w 11 -s even -t 1 -q 10 -h 10`
     - split W12: `timeout 5s <bin> -r B3/S23 -v c/7 -w 12 -s even -t 1 -q 10 -h 10`
     - hybrid W6: `timeout 5s <bin> -r B3/S23 -v c/4 -w 6 -s even -f 1 -t 1 --lookahead-method hybrid --lookahead-budget 32 --split-cache-bits 14`
     - hybrid W10: `timeout 5s <bin> -r B3/S23 -v c/7 -w 10 -s odd -t 4 -q 10 -h 10 --lookahead-method hybrid`
   - **SAFETY audit:** every new or modified `unsafe` block/`unsafe impl` in `rust/app` must have a preceding `// SAFETY:` comment; `rust/qfind-pure-rs` remains `#![forbid(unsafe_code)]`.
   - **Portability (unconditional):** all three required targets must be checked before each stage exit: install missing Rust targets with `rustup target add x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu aarch64-apple-darwin` (or use equivalent CI), then run `cargo check --manifest-path rust/app/Cargo.toml --target x86_64-unknown-linux-gnu`, `--target aarch64-unknown-linux-gnu`, and `--target aarch64-apple-darwin`; fail the gate if a required target cannot be checked rather than skipping it.
   - **Dump compatibility (bidirectional `.dmp`):** use a short `-t 1 -f 1` case at W7 and a second at W10 (e.g. `-r B3/S23 -v c/7 -w 7 -s even -f 1 -t 1 -q 10 -h 10` and `-r B3/S23 -v c/7 -w 10 -s odd -f 1 -t 1 -q 10 -h 10`), always wrapping save runs that can run long with `timeout 5s` (or kill after the first `State dumped to` line; `-d` is a dump prefix, not a depth cap). For each case: (a) run C `./qfind ... -a 0 -d /tmp/qfind-rs/qfind-dmp-c` under `timeout 5s`, note the printed `/tmp/qfind-rs/qfind-dmp-cgold` or `/tmp/qfind-rs/qfind-dmp-cblue` file, and load it with Rust `<prod-bin> -l <file> -p`; (b) run Rust `<prod-bin> ... -a 0 -d /tmp/qfind-rs/qfind-dmp-r` under `timeout 5s`, note the printed file, and load it with `./qfind -l <file> -p`. Require both binaries to parse and preview/continue without error, and compare preview/result output under the same print flags; record paths and outputs. (`./qfind` is the C reference built by `tools/bench_classes.sh`; `current/` holds the C source `qfind.c`/`common.h`, and `current/qfind.c` is not an executable path.)
5. **Memory gate:** Peak RSS from benchmark logs must stay <16 GiB and not materially regress Wave 5; any track that increases peak RSS by >10% on a case or adds >1 GiB of touched memory needs a written justification. O41 is the main track expected to trigger this rule (current short W12 peaks ~300-410 MB, long ~661 MB, fair W12 1058/1149 MB, plus ~576 MiB); O41 requires an explicit exception or reverts the default W12 bits to 21. O37a's optional 16384-entry cache may also trigger it (see O37); if its case RSS delta exceeds 10% without justification, keep 8192 or a smaller validated cache size, not the 16384-entry expansion.
6. **Paired same-session baseline procedure:** first run `mkdir -p /tmp/qfind-rs`; save the pre-change Rust release binary as `/tmp/qfind-rs/qfind-w5-baseline` (and each stage baseline) before editing. For a same-session regression check, run the two Rust binaries interleaved on the targeted cases (or run the same suite with `--rust-bin /tmp/qfind-rs/qfind-w5-baseline` and `--rust-bin rust/app/target/release/qfind` back-to-back against C, using C-normalized ratios from the same session); compare medians of the two Rust binaries or their C-normalized group ratios. If a suite is repeated, run two complete same-session pairs and treat only a consistent difference beyond 1% as a regression signal.
7. **Rollback:** Each track is separable. Revert a sub-change if (a) it fails parity/replay/`la-verify` or a new `unsafe` lacks a SAFETY comment, (b) it causes any group's ratio to worsen beyond noise in a same-session paired interleaved comparison (or in two repeated suites; cross-session 10-20% drift is not a regression signal), or (c) its targeted benchmark gain does not reproduce in two independent runs. Keep `AGENTS.md` pitfalls in place when reverting: `PairTables::prebuild_all` capped at W<=5; eager split initialization only in pure split mode or the adaptive W10/11 cone-calibration probe, never hybrid; incremental watermark `done = i13`; `mask != 0` guard in wrap decode; one-node dynamic pickup (`search.rs:2234`, called `schedule(dynamic,1)` in `AGENTS.md`).

## 8. Open Risks and Unresolved Questions

- **Short-b/c and long-c pair paths need prototypes.** Midpoint short-c 0.523 and long-c 0.503 are thin minimum margins that rely on O38a+O39 delivering 5-10% on W6/W7 cases and 2-4% on W4/W5 without direct wall measurements; short-b ideal needs O38b startup stretch plus O44's short-b deep contribution; short-c and long-c ideal paths need O44's deep W6/W7 stretch track (or equivalent measured gains) because O38b addresses startup only; short-c also needs O39's combined W4/W5 stretch shares (`c_c10_w4_even_t4`/`c_c10_w5_even_t4` at 5% total each). O38b W7 relocation and W6 mask/BFS hypotheses are unproven; the W6 idea must be distinguished from the rejected runtime W6 bucket-mask cache and must include BFS successor enumeration or be dropped. O44's deep pair-kernel hypotheses are also unproven prototype candidates with their own gates; if O44 misses its 6.6% short-c / 1.1% short-b deep / 2.2% long-c incremental gates, short-c/long-c remain at midpoint and short-b at ~0.501 table with O38b startup stretch; all miss 0.500 under the conservative table anchor (short-b log anchor ~0.487).
- **Long-d ideal 0.500 depends on O37b/O36 stretch.** Measured O34 gain on `ld_c4_w10_spl_t4` is only 2.4% versus provisional 10.5% on `ld_c5_w12_spl_t4`; moving midpoint long-d 0.516 to ideal 0.500 needs O37b extra ~6% on each factored case beyond its 8% plan, or O36 ~17% total beyond O34 on `ld_c4_w10_spl_t4`. The initial plan's long-d minimum also depends on the provisional 2-round `ld_c5_w12_spl_t4` factor (repeat before acceptance) and on the final-candidate calibration check (re-recorded on the final O36+O37b build because either track can change calibration): if final auto mode selects split on `ld_c5_w11_fac_t4`/`ld_c6_w10_fac_t4` and O36 does not meet the >=8% gate there, long-d midpoint is ~0.527 (one case) or ~0.538 (both), missing 0.526 and requiring re-plan.
- **Matched_mt depends on unproven W8 kernel work.** O34-only proxy is 0.543; O37a must deliver ~8% additional (including only a tentative 1.7% list-decode result) to reach ~0.499. If O37a only matches decode (~1.7%), matched-mt is ~0.534 and misses 0.526; if O34 only hits its 3% floor, the absolute matched_mt thresholds still apply.
- **W8 auto table-mode policy, help text, and fixtures.** O35 changes the `det_t1` search tree for `f_c5_w8_odd_t1`, may regress narrow `c/6 w8 -t 1`, and changes two search-fixture outputs if adopted; the two help-fixture updates are standalone and unconditional. It requires fair-suite policy sign-off; without it, `non_default` fallback is ~0.502 and needs O43 to reach 0.500.
- **2-round provisional probes and cross-run short-a result.** Several factors (`ld_c5_w12_spl_t4`, `ld_c6_w10_fac_t4`, W8 c18 in E3, and the O35-alone d2 E1 probe) used 2 rounds; the Section 6 O34+O35 d2 factor 0.868 comes from the 3-round E3 row and is not marked P; short-a 0.421 is a cross-run ratio-to-C with smaller interleaved per-case gains. All provisional factors are marked P and must be repeated with >=3 interleaved rounds before final acceptance.
- **Shared host noise.** 1-4% effects need repeated rounds; several early one-off probes (W10 split bits, A1/A2) changed when repeated. Treat any future <2% claim as tentative.
- **Hybrid switch policy.** Worker-persistent switch is measured on one hybrid benchmark case and one fixture. If other hybrid workloads have cheap cone after one expensive test, a two-overflow threshold or per-phase reset may be needed; tune only with hybrid-specific fixtures.
- **Portability/codegen after `AlignedBuf` layout change.** The struct layout changes codegen subtly; test builds for all three required target triples as in Section 7 and ensure `unsafe impl Send/Sync` bounds are correct for `T: Send/Sync`.
- **Disposable analysis scripts and outputs were removed.** `/tmp/quick_bench*.py`, `/tmp/parse_annotate.py`, prototype copies/targets, and callgrind outputs no longer exist; only the numbers recorded here are relied upon.

### Rejected or Deferred Directions (do not repeat without new evidence)

- O30 dense factored projection (6-9x slower previously; `rust/CHANGES.md` Section 15.1, O30 bullet).
- Lazy `ext33` at W=6/7; W=6 runtime bucket-mask cache; W=6..8 level-wide pair projection; c/3 level-wide projection; `L0_SPLIT_BITS=10`.
- Factored wrapper early-out removal (`A1`) as implemented (+3.7% measured).
- Per-level hybrid split flag (no effect); use worker-persistent switch.
- W=10 split cache bits 18/20+ (tie/slow measured); W=11 untested; W=12 bits 22 deferred to optional O41 with memory exception.
- W=8 pair-table elimination via Kronecker masks as a primary track; O35 auto-factored covers benchmark cases with less code, and O43 covers the rejected-policy fallback.
- Changing benchmark cases, C reference, `.dmp` formats, or enabling lookahead caching by default.
