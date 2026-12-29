# qfind-rs Handoff — Wave 5 Optimizations Paused

**Written:** 2026-12-28T17:13:51-07:00  
**Notice:** Every claim in this document was true at the timestamp above, but repository, build, or environment state may have moved on. Verify current git status, branch, files, and build state before acting on it.

---

## Current Objective & Why Paused

- **Active goal:** Run an autonomous (human-interventionless) EGM optimization loop to bring Rust speed over `current/qfind -DINNER_SPLIT` to **+70–90% faster** across all four priority classes `(a)`, `(b)`, `(c)`, `(d)` (plus `--long` and `--fair` suites), while preserving all hard invariants in `/home/[NAME REDACTED, USE USERNAME]/code/ca/qfind-rs/AGENTS.md`.
- **Why paused:** The user requested pausing the current optimization round and creating this handoff for another agent harness. Earlier, the delegated `DeepCoder` subagent hit `RESOURCE_EXHAUSTED` (HTTP 429 quota) twice and the server restarted, stopping all subagents and background tasks. The workspace was left mid-edit on Wave 5.

## Working Environment & Repository State

- **Repo:** `/home/[NAME REDACTED, USE USERNAME]/code/ca/qfind-rs` (`Linux aarch64`)
- **Branch / HEAD:** `main` at `47f8d89` (`50%`), up to date with `origin/main` (last 5 commits: `47f8d89`, `3b4ab6b`, `b6b4f9f`, `728d635`, `72598c0`).
- **Processes & stray files:** No running `qfind`/`cargo`/`bench` background processes; no stray `*.dmp` files in the repo root.
- **Reference directories:** `current/`, `original-2.4b/`, `original-with-readouts/`, and `experiments/` are clean (0 modifications).
- **Modified (unstaged) files (10 files; `7032 insertions(+), 3188 deletions(-)`):**
  - `AGENTS.md` (already includes the `-d` vs `-i` CLI flag fix)
  - `rust/CHANGES.md` (documents through Section 14 / Wave 4 post-audit fixes; Wave 5 is not yet logged)
  - `rust/audit.jsonl` (last gate run `2026-12-16T02:42:01Z`, `15/15` checks passed)
  - `tools/bench_classes.sh` (includes `--fair` and `--long` suites and `--c-cc <gcc|clang>`)
  - `rust/app/src/qfind/params.rs` (auto-factored at `W >= 9` even at `-t 1`; auto-split at `W >= 10` for `< c/6`; width-scaled default `split_cache_bits`: `10|11 => 19`, `12 => 21`, `_ => 22` unless explicit)
  - `rust/app/src/qfind/queue.rs`, `rust/app/src/qfind/sys.rs` (`Zeroable` marker trait bounding `try_alloc_zeroed_vec` and `AlignedBuf`)
  - `rust/app/src/qfind/search.rs` (last modified `2026-12-16 21:11`, 2,836 lines)
  - `rust/app/src/qfind/lookahead.rs` (last modified `2026-12-16 21:12`, 7,373 lines)
  - `rust/app/src/qfind/tables.rs` (last modified `2026-12-16 21:26`, 3,574 lines — **newer than the compiled release binary**)
- **Untracked files:**
  - `docs/designs/qfind-rust-optimizations-wave5.md` (Wave 5 plan, Tracks O29–O33)

## Build & Verification State (Paused Mid-Edit)

- **`rust/app` does NOT currently compile.** `cargo check --manifest-path rust/app/Cargo.toml --all-targets` fails with 3 identical `E0599` errors:
  - Missing method: `PairTables::bucket_entries_u8_nonempty_w7` in `rust/app/src/qfind/tables.rs` (only `bucket_entries_u8_nonempty_w6` at line `1432` and `bucket_entries_u8_nonempty_w8` at line `1458` exist).
  - Call sites in `rust/app/src/qfind/lookahead.rs`: lines `2309`, `2384`, and `2497`.
- **`rust/app/target/release/qfind` is stale:** built at `2026-12-16 21:16`, before the last `tables.rs` edit (`2026-12-16 21:26`). Do not benchmark it until the tree compiles and is rebuilt.
- **`rust/qfind-pure-rs` compiles cleanly:** `cargo check --manifest-path rust/qfind-pure-rs/Cargo.toml --all-targets` passed.
- **Partial Wave 5 state detected (inspect diffs before assuming completion):**
  - Present in `lookahead.rs`: `r11`-keyed `SplitMeta`/`L0SplitTable` with `word_masks` (`L0_SPLIT_BITS = 9`), `SplitU12Plan` (`p22_ov`/`p22_any`), `SplitSideCache`, `valid11_pair`, and `ext33_for_*` call sites.
  - Present in `tables.rs`: `ext33_u32` (for `W <= EXT33_MAX_WIDTH`), `low_evolve_flat`/`high_evolve_flat`, `BuildScratch`, `bucket_entries_u8_nonempty_w6`, and `bucket_entries_u8_nonempty_w8`.
  - Not matched by grep at pause time (may be reverted, unimplemented, or named differently): `bucket_entries_u8_nonempty_w7`, `low_half_fwd`/`high_half_fwd`, `valid11_fac`.
- **Verification baseline before Wave 5 edits:** see `rust/CHANGES.md` Section 14.4–14.5 for the last verified post-audit benchmark numbers and passing test/oracle results (`16/16` unit tests, `341/341` `trycmd`/replay, `667/667` pure-kernel gate, `35/35` `la-verify` runs).

## Key Artifacts & Reference Paths (Do Not Duplicate Here)

- **Repo rules, invariants, CLI flags, known pitfalls:** `/home/[NAME REDACTED, USE USERNAME]/code/ca/qfind-rs/AGENTS.md`
- **Wave 5 design plan (O29–O33) & baseline ratios:** `/home/[NAME REDACTED, USE USERNAME]/code/ca/qfind-rs/docs/designs/qfind-rust-optimizations-wave5.md`
- **Earlier optimization waves (reference):**
  - `/home/[NAME REDACTED, USE USERNAME]/code/ca/qfind-rs/docs/designs/qfind-rust-optimizations.md`
  - `/home/[NAME REDACTED, USE USERNAME]/code/ca/qfind-rs/docs/designs/qfind-rust-optimizations-wave2.md`
  - `/home/[NAME REDACTED, USE USERNAME]/code/ca/qfind-rs/docs/designs/qfind-rust-optimizations-wave3.md`
- **Change log & latest verified benchmarks (Section 14):** `/home/[NAME REDACTED, USE USERNAME]/code/ca/qfind-rs/rust/CHANGES.md`
- **Benchmark harness:** `/home/[NAME REDACTED, USE USERNAME]/code/ca/qfind-rs/tools/bench_classes.sh`
- **Prior conversation artifacts (in Antigravity brain dir; may not be auto-loaded in another harness):**
  - `/home/[NAME REDACTED, USE USERNAME]/.gemini/antigravity/brain/cf597332-e614-47dc-8e5e-127164cf51e1/learning_proposal.md` (pending approval — do **not** apply to `AGENTS.md` without user approval)
  - `/home/[NAME REDACTED, USE USERNAME]/.gemini/antigravity/brain/cf597332-e614-47dc-8e5e-127164cf51e1/concepts_brief.md`
  - `/home/[NAME REDACTED, USE USERNAME]/.gemini/antigravity/brain/cf597332-e614-47dc-8e5e-127164cf51e1/goldfish_review_report.md` (previous wave review)

## Other Deferred / Pending Items from Earlier Turns

1. **`learning_proposal.md` for `AGENTS.md`:** Awaiting explicit user approval before editing `AGENTS.md` (still unapproved).
2. **Full Rust codebase bug-audit (`/egm-review-loop`):** User had previously asked to run a 6-partition bug audit across all Rust files (`16` files); it was waiting on confirmation and was superseded by the Wave 5 optimization loop request.
3. **External audit notes (`2026-12-14`):** Earlier post-audit fixes (Section 14 of `rust/CHANGES.md`) addressed most items, including auto-split for `W >= 11 < c/6`, `W = 9` auto-factored, `depth 1/2`, `-c 18`, `hybrid`, `Zeroable`, and `-d` vs `-i` in `AGENTS.md`. Note that the current environment is Linux `aarch64` without `libomp-dev`, so `bench_classes.sh` compares against GCC (`gcc -O3 -mcpu=native -fopenmp -DINNER_SPLIT`), not clang+libomp.

## Environment Caveats

- `rg` is not installed; use `grep -n`.
- Keep all edits out of `current/`, `original-2.4b/`, `original-with-readouts/`, and `experiments/`.
- Check `rust/app-cases/trap-147-v.toml` expectations when changing `W < 10` default `split_cache_bits` (asserts `22` = `1152 MB` in `W = 6` hybrid stdout).
- Remember `-d <prefix>` is the dump filename prefix, not DFS depth; wrap wide `la-verify` smoke runs in `timeout 5s` (exit `0` or `124` clean; `101` is a mismatch).

## Recommended Next Steps

1. Run `git diff rust/app/src/qfind/tables.rs` (and check `lookahead.rs` lines `2295–2515`) to understand why `bucket_entries_u8_nonempty_w7` is missing — restore/implement it (or align the 3 call sites in `lookahead.rs` if `W = 7` layout changed deliberately).
2. Run the full verification suite from `AGENTS.md` Section 4:
   - `cargo fmt --manifest-path rust/app/Cargo.toml --check`
   - `cargo clippy` (default and `--all-features`, `-D warnings`) on both `rust/app` and `rust/qfind-pure-rs`
   - `cargo test --manifest-path rust/app/Cargo.toml --all-targets`
   - `rust-anything gate rust/qfind-pure-rs`
   - Differential oracle `--release --features la-verify` sweep across `W = 4..=14`, pair/factored/split/hybrid/cache/`depth 1-3`, `-t 1` and `-t 4`
   - Clean production `--release` rebuild + `rust-anything app replay` (`341/341`)
3. Benchmark the clean Wave 5 build with `./tools/bench_classes.sh` (short 5-round `--class all`, `--long`, and `--fair`) and compare against the baseline in `docs/designs/qfind-rust-optimizations-wave5.md`.
4. Finish, tune, or revert remaining O29–O33 tracks in `docs/designs/qfind-rust-optimizations-wave5.md` until all four priority classes reach the +70–90% target (or report the measured ceiling if blocked by algorithmic/hardware limits), then update `rust/CHANGES.md` (Section 15) with final verified numbers.
5. Check with the user before applying `learning_proposal.md` to `AGENTS.md` or kicking off the separate 6-partition full-codebase bug audit.

## Suggested Skills

When picking this up in the next harness, invoke the Skill tool for the following (where available):
- `systematic-debugging` — diagnose the `tables.rs` / `lookahead.rs` mid-edit mismatch (`bucket_entries_u8_nonempty_w7`) and any `la-verify` or benchmark regressions.
- `verification-before-completion` — enforce running fmt, clippy, unit tests, `rust-anything gate`, `la-verify`, clean release rebuild, `rust-anything app replay`, and benchmarks before reporting results.
- `rust-anything` — run `rust-anything gate rust/qfind-pure-rs` and `rust-anything app replay` parity checks.
- `egm-review-loop` (or `requesting-code-review`) — review Wave 5 changes / run the deferred full Rust bug audit.
- `egm-brainstorm` / `egm-draft` (if further optimization waves beyond O29–O33 are needed to hit +70–90%).
