# Goldfish Annotated Review Report

**Status:** converged — two consecutive clean rounds (rounds 15 and 16); no Blocker or Major findings remain
**Target:** `concepts_brief.md`, `docs/designs/qfind-rust-optimizations-wave6.md` (full files)
**Round 1 reviewers:** design_critic, implementation_readiness, codebase_details, structural, comprehension (all completed)

## Prioritized Findings & AI Suggestions (round 1, consolidated)

### [Issue 1] Long-d projection arithmetic and cross-document conflict [design_critic, implementation_readiness, structural, comprehension] - Severity: Blocker
*   **Affected Scope:** `concepts_brief.md:100,136`; `docs/designs/qfind-rust-optimizations-wave6.md:210,431-436,447,456`
*   **Discrepancy Description:** The brief claimed planned long-d `0.515` and Stage 3 `<=0.500`; the design claimed `0.506` and inconsistent required reductions (`4.7%/10.3%`), while the stated per-track assumptions actually yielded ~0.518 and different extra-gain requirements. `matched_mt` and long-d also used `0.533`/`0.547` values not derivable from E3.
*   **Rationale:** The central feasibility path must follow arithmetically from the case baselines and stated track factors; inconsistent anchors make acceptance and risk decisions impossible.
*   ***AI Suggestion:*** PROPOSE FIX
*   ***Justification:*** Recomputing from case ratios and track factors gives long-d O34-only proxy `0.552`, plan `0.516` (minimum met; needs another 3.1% group reduction, or ~6% extra on each factored W10/11 case, for 0.500), and matched-mt O34-only proxy `0.543`, plan `0.499` with an 8% O37 target.
*   ***Proposed Edit:*** Rewrote Section 6 projections and all references in both docs; aligned brief and design to the recomputed values and explicit sensitivity conditions. Applied.

### [Issue 2] "Experiment-backed" column mixed measurements with extrapolations [design_critic, implementation_readiness, structural, comprehension] - Severity: Major
*   **Affected Scope:** `docs/designs/qfind-rust-optimizations-wave6.md:429-450`; `concepts_brief.md:89-100`
*   **Discrepancy Description:** The column claimed only direct E1-E4 A/B results, yet changed Long (a), Long (b), Short (b), and `det_t1` without direct measurements; matched-mt `0.533` did not follow from E3; `non_default 0.499` was called measured despite no full-suite run.
*   **Rationale:** Readers must distinguish full-suite measurements from stop-limited per-case probes and pure plan projections.
*   ***AI Suggestion:*** PROPOSE FIX
*   ***Justification:*** Only short (a) has a direct full-suite run (0.421x); O34-only proxies exist only for long-d, matched-mt, and Stage-1 non-default; other groups stay at baseline in the evidence column.
*   ***Proposed Edit:*** Replaced the column with "Direct / O34-only evidence" and explicit measurement rules; moved all other figures to the plan-projection columns. Applied.

### [Issue 3] W=8 replay-fixture count and names wrong [design_critic, implementation_readiness, codebase_details, structural, comprehension] - Severity: Major
*   **Affected Scope:** `concepts_brief.md:81,101`; `docs/designs/qfind-rust-optimizations-wave6.md:145,187,293,484`
*   **Discrepancy Description:** Claimed 8 W=8 replay fixtures change output; only `regress-01-c5-w8-odd` and `trap-150-r` reach table selection and contain `Lookup tables:` (the other six `-w 8` cases are argument-error traps). No update procedure or reason location was specified.
*   **Rationale:** Implementation guidance must name the exact fixtures and avoid sending implementers to six nonexistent outputs.
*   ***AI Suggestion:*** PROPOSE FIX
*   ***Justification:*** Verified by scanning all `rust/app-cases/*.stdout` with `Width: 8` and `Lookup tables:`; only those two files match. Both preserve ship/depth results.
*   ***Proposed Edit:*** Updated every count/reference to the two named fixtures and added the fixture-command/update/reason procedure in O35 and Section 7. Applied.

### [Issue 4] O35 fairness premise on `det_t1` not addressed [design_critic, structural, comprehension] - Severity: Major
*   **Affected Scope:** `docs/designs/qfind-rust-optimizations-wave6.md:143-145,186-190,291`; `concepts_brief.md:70,81,134`
*   **Discrepancy Description:** O35 changes `f_c5_w8_odd_t1` from pair to factored auto while `det_t1` claims identical fixed-work search trees except the W9 exception; the docs counted O35's gain in `det_t1` without deciding the policy conflict. The harness comment does not "explicitly allow" W8 divergence.
*   **Rationale:** Measurements must remain apples-to-apples; O35's `det_t1` gain is not fixed-work evidence.
*   ***AI Suggestion:*** PROPOSE FIX
*   ***Justification:*** `det_t1` already meets both targets at 0.432 without O35. Make O35 conditional on explicit fair-suite policy sign-off, exclude its `det_t1` gain from all path accounting, and state fallback behavior for `non_default` if rejected.
*   ***Proposed Edit:*** Added fair-suite policy risk to O35, Section 7 gate, and brief; set `det_t1` plan to baseline 0.432 with no O35 gain; added `non_default` fallback note. Applied.

### [Issue 5] O35/O40 acceptance gates cannot be met by each track alone [design_critic, implementation_readiness, structural, comprehension] - Severity: Major
*   **Affected Scope:** `docs/designs/qfind-rust-optimizations-wave6.md:170,189,243-246,458`
*   **Discrepancy Description:** O35 and O40 each required `non_default <=0.500` even though only their combination with O34 reaches ~0.500; O40's expected-effect sentence conflated Stage-1 and later O36/O38 numbers.
*   **Rationale:** Each track must have an independent acceptance gate plus a separate cumulative stage gate.
*   ***AI Suggestion:*** PROPOSE FIX
*   ***Justification:*** Per-case measurements: O35 alone gives ~0.526; O40 alone ~0.520; O34+O35+O40 ~0.500; O38/O36 plan adds to ~0.478.
*   ***Proposed Edit:*** Split "Acceptance (track)" from "Stage gate" for O34/O35/O40, corrected O40 expected-effect wording. Applied.

### [Issue 6] O38 W6 Kronecker does not cover BFS successor table builds [design_critic, implementation_readiness, comprehension] - Severity: Major
*   **Affected Scope:** `docs/designs/qfind-rust-optimizations-wave6.md:161-162,220-226`; `concepts_brief.md:74`
*   **Discrepancy Description:** BFS successor generation (`process`/`fetch_successors`) calls `table_for*` and triggers `build_table`, so W6 lookahead mask work alone cannot make tiny BFS-only runs avoid full pair tables as claimed. `search.rs` was absent from O38 targets.
*   **Rationale:** The startup-gain path for `b_c3_w6`/`b_2c5_w6` requires a complete mechanism or the assumption must be removed.
*   ***AI Suggestion:*** PROPOSE FIX
*   ***Justification:*** Either add mask-based successor enumeration in `process`/`fetch_successors` (`search.rs:615,1326-1425`) to O38 or narrow the track and drop the W6 startup assumption. Acceptance must reflect the chosen scope.
*   ***Proposed Edit:*** Rewrote O38 mechanism 2 to cover both lookahead and BFS successor paths or explicitly narrow the track; added `search.rs` targets and conditional acceptance text. Applied.

### [Issue 7] O38 W7 "defer eager init_half_masks when run is short/BFS-only" unactionable [implementation_readiness, comprehension] - Severity: Major
*   **Affected Scope:** `docs/designs/qfind-rust-optimizations-wave6.md:221,223,226,482`
*   **Discrepancy Description:** No run-length/BFS-only signal exists at table-build time; lazy triggering on first lookahead still pays cost during search; acceptance omitted `b_c2_w7_odd_t1`.
*   **Rationale:** The implementer needs a concrete deferral point, fallback behavior, and explicit gate for the worst short-b case.
*   ***AI Suggestion:*** PROPOSE FIX
*   ***Justification:*** `init_half_masks` is currently called unconditionally from `Tables::build` (`tables.rs:3456`). Moving it to first deepening (`search.rs:854`, before `finish_prebuild_parallel`) lets BFS-only runs such as `b_c2_w7` finish without it while deep searches pay it once; BFS fallback via pair tables must be tested for regressions.
*   ***Proposed Edit:*** Replaced the deferral wording with the first-deepen relocation, added fallback/regression checks and explicit `b_c2_w7` and other case thresholds. Applied.

### [Issue 8] `matched_mt` O34 projection overstated; O37 requirements inconsistent [implementation_readiness, structural, design_critic] - Severity: Major
*   **Affected Scope:** `docs/designs/qfind-rust-optimizations-wave6.md:210,349-351,449,457`; `concepts_brief.md:134`
*   **Discrepancy Description:** E3's -4.2%/-5.4% factors give matched-mt ~0.543, not 0.533; "~7%" to reach 0.496 and "if O37 only 2%, matched-mt ~0.52, minimum met" were both wrong (needs ~8% to 0.496; 2% gives ~0.532 and misses minimum).
*   **Rationale:** Acceptance gates must match the actual measured baseline.
*   ***AI Suggestion:*** PROPOSE FIX
*   ***Justification:*** Recompute matched-mt baseline `sqrt(0.658*0.958 * 0.494*0.946) = 0.543`; needs ~3.1% for 0.526 and ~7.9% for 0.500; O37 plan target is 8%.
*   ***Proposed Edit:*** Updated Section 4 O37, Section 6, brief Stage 3, and open risks to 0.543 O34-only and 0.499 plan with 8% O37 requirement. Applied.

### [Issue 9] O36 proposed skipping "zero words under word_mask" is a no-op or unsound [implementation_readiness] - Severity: Major
*   **Affected Scope:** `docs/designs/qfind-rust-optimizations-wave6.md:194,198`
*   **Discrepancy Description:** `split_half_set_w` sets a word_mask bit only when `acc != 0`, so there are no masked zero words to skip; broadening the mask and skipping stores can leave stale words visible under the mask.
*   **Rationale:** Unsound optimization proposal in a correctness-sensitive cache path.
*   ***AI Suggestion:*** PROPOSE FIX
*   ***Justification:*** Remove that suggestion and state the invariant that every word covered by `word_mask` must be written; keep safe alternatives.
*   ***Proposed Edit:*** Rewrote O36 mechanism and risks, explicitly warning against the stale-word idea. Applied.

### [Issue 10] Short-c baseline 0.561 vs 0.560 and case-ratio inconsistencies [design_critic, codebase_details, structural, comprehension] - Severity: Major
*   **Affected Scope:** `docs/designs/qfind-rust-optimizations-wave6.md:45,57-65,430,442`; `concepts_brief.md:28,40`
*   **Discrepancy Description:** Log prints short-c 0.560; design used 0.561 and wrong gap percentages; concepts case ratios came from rounded displayed medians (`0.444`/`0.497`/`0.540`) while design used Delta-derived ratios (`0.461`/`0.498`/`0.541`).
*   **Rationale:** Gap arithmetic and case ratios must use one consistent derivation.
*   ***AI Suggestion:*** PROPOSE FIX
*   ***Justification:*** Standardize group baselines on printed log values (short c = 0.560, needs 6.1%/10.7%) and case ratios on `1 + Delta/100`.
*   ***Proposed Edit:*** Fixed design baseline row and concepts case ratios; documented derivation in both docs. Applied.

### [Issue 11] Cross-cutting citations, terminology, and provenance gaps [codebase_details, structural, comprehension] - Severity: Major
*   **Affected Scope:** both documents throughout; `docs/designs/qfind-rust-optimizations-wave6.md:10,131-166,194-195,256-423,487`; `concepts_brief.md:10,16-20,58-74,116`
*   **Discrepancy Description:** Verified-table provenance not identified; benchmark groups/case names/stop-N/IQR/Directive terms undefined; hybrid range `1669-1720` missed the cone call; `choose_table_mode` range 152-158 cut the condition; `ensure_split_level` call is at 7727; `L0SplitTable` is 820-834; `split_compute_union_w` ends ~7240; `FactoredTables` has 16 AlignedBuf fields; "Kromecker" typo; "W=6 tracks" typo; "long-d W10 ledger case" undefined; `look_ahead_factored_w` ends 3014; E3 had redacted username placeholder and undefined `$BASE`/`$EXP`; `learning_proposal.md` not in repo; callgrind outputs removed; E3 second-run baseline wording wrong; W=8 fixture regeneration procedure unclear.
*   **Rationale:** Implementation map and experiment log must be accurate, reproducible, and readable without hidden conversation context.
*   ***AI Suggestion:*** PROPOSE FIX
*   ***Justification:*** All listed line refs were verified against source and corrected; added Section 1.1 terminology/provenance, fixed commands and variables, marked disposable outputs removed, aligned W=8 wording, and qualified external handoff references.
*   ***Proposed Edit:*** Applied throughout the rewritten design doc and concepts brief. Applied.

### [Issue 12] O36/O37/O39/O41 citation and scope nits; O41 memory gate [codebase_details, implementation_readiness, structural] - Severity: Nit
*   **Affected Scope:** `docs/designs/qfind-rust-optimizations-wave6.md:195,231-232,251,477`
*   **Discrepancy Description:** O39 listed `search.rs:1429-1650` (look_ahead_mode) instead of queue/process ranges; O41 lacked files/effort and used nonexistent `la_c7_w12`/`la_c8_w12` names; O41's ~604 MB increase triggers the >10% memory gate without exception handling in acceptance.
*   **Rationale:** Fix actionable detail and gate consistency.
*   ***AI Suggestion:*** PROPOSE FIX
*   ***Justification:*** Corrected ranges; added O41 `params.rs:185-191` config point and tiny effort; renamed cases to `la_c7_w12_spl`/`la_c8_w12_spl`; required written memory exception for O41.
*   ***Proposed Edit:*** Applied.

### [Issue 13] Remaining nits: A2 tentative status, short-b tiny-case count, W8/Kronecker attribution, ordering, ratio wording [design_critic, implementation_readiness, structural, comprehension] - Severity: Nit
*   **Affected Scope:** `docs/designs/qfind-rust-optimizations-wave6.md:24,80,98,118,162,168-252,322,423,454,485`; `concepts_brief.md:41,52,73,74,82,91`
*   **Discrepancy Description:** A2 `1.7%` was labeled supported despite the <2% inconclusive rule; "four tiny" vs "three tiny" counts differed; 80.4% attribution flipped between grouped and `init_half_masks` alone; "same kernel family" obscured packed W8 vs non-packed W9-12; Section 4 "ranked" order was O-number rather than execution priority; split-cache memory said "per half" though 288 B is total across both halves; "regresses below baseline" had wrong direction; brief line 82 said only lookup line despite trace changes.
*   **Rationale:** Keep evidence labels, terminology, priority, and arithmetic unambiguous.
*   ***AI Suggestion:*** PROPOSE FIX
*   ***Justification:*** A2 marked tentative and pending repeat; four tiny short-b cases named; grouped attribution used consistently; packed vs non-packed distinguished; added execution priority table and clarified O37 split (O37a/b); memory formula corrected to 144 B per half / 288 B total; ratio wording fixed; brief updated to summary and trace lines.
*   ***Proposed Edit:*** Applied in both docs.

## Applied Changes (round 1)

- Rewrote `concepts_brief.md` and `docs/designs/qfind-rust-optimizations-wave6.md` with corrected arithmetic, provenance, terminology, experiment commands, fixture names, conditional O35 fairness handling, O38 mechanism/acceptance revisions, O36 soundness fix, and transparent measured-vs-projected tables.
- No production source, benchmark script, or reference file was edited.


## Round 2 Findings & Resolution

**Round 2 reviewers:** design_critic, implementation_readiness, codebase_details, structural+comprehension (all completed)

### [R2-1] O38 proposed W6 bucket-mask mechanism conflicts with rejected Wave 5 W6 bucket-mask cache [implementation_readiness] - Severity: Blocker
*   **Scope:** design O38 mechanism 2, rejected directions, brief alternatives.
*   **Discrepancy:** Wave 5 rejected a W6 bucket-mask cache after regression; O38 proposed W6 Kronecker bucket-mask tables without distinguishing it or providing new evidence.
*   **Suggestion:** PROPOSE FIX
*   **Action:** Split O38 into committed O38a (level-state compaction, no new mask tables) and experiment-gated O38b; explicitly state W6 half-table mask prototype is distinct from rejected runtime cache, must pass >=10% wall gate on tiny W6 cases including BFS successor path, else dropped. Applied.

### [R2-2] O38 W6 BFS-successor fork and W7 init_half_masks deferral unproven [implementation_readiness, design_critic, codebase_details] - Severity: Major
*   **Scope:** design O38 mechanism 2/3, acceptance, Section 6.
*   **Discrepancy:** O38 left "either add BFS successor path or drop" unresolved; W7 deferral claimed 12% gain but `init_half_masks` comment estimates <0.25 ms and BFS lookahead fallback may cost table builds.
*   **Suggestion:** PROPOSE FIX
*   **Action:** Made both explicit experiment-gated O38b hypotheses with exact width==7 guard, BFS fallback note, >=10% wall gate for b_c2 and no >1% W7 regression; lowered midpoint short-b factors to assume O38a+O39 only, moved O38b gains to stretch path. Applied.

### [R2-3] O39 names test-only same_state functions and leaves mechanism vague [implementation_readiness, codebase_details] - Severity: Major
*   **Scope:** design Section 3/5, O39.
*   **Discrepancy:** Cited queue.rs:545-566 (`same_state`, `#[cfg(test)]`) instead of production `same_state_with_path` (466-488), `same_state_flipped_with_path` (491-513), `is_visited_with_prefix` (516-541); row/parent already inline.
*   **Suggestion:** PROPOSE FIX
*   **Action:** Corrected citations, specified call-site base-index hoisting and symmetry-path specialization, fixed acceptance threshold >=2% (individual) with stretch thresholds, and included W4/W5/n_c4 cases. Applied.

### [R2-4] O38/O39 acceptance omitted several cases whose factors they carry; stage gates unclear [implementation_readiness, structural] - Severity: Major
*   **Scope:** design O38/O39 acceptance, Section 6 factors.
*   **Discrepancy:** Factors for c_2c7, c_c10_w4/w5, n_c4, n_c6 had no track acceptance; c_c10_w4 factor required 8% beyond O39's expected effect.
*   **Suggestion:** PROPOSE FIX
*   **Action:** Rebuilt midpoint/stretch factors conservatively (midpoint c_c10_w4 0.96/c_c10_w5 0.97; stretch 0.95), added all affected cases to O38/O39 combined stage gate and stretch thresholds, and recomputed short-b/c/long-c projections. Applied.

### [R2-5] Ideal 0.500 not met by midpoint projections for short b/c and long d [design_critic, implementation_readiness, structural] - Severity: Major
*   **Scope:** success criteria and Section 6.
*   **Discrepancy:** Midpoint values 0.501/0.510/0.516 lacked allocated stretch mechanisms/acceptance; ideal target not traceable.
*   **Suggestion:** PROPOSE FIX
*   **Action:** Added explicit stretch/ideal column and gate: O38b stretch factors give short b 0.483 log / 0.498 table and short c 0.497, long c 0.495; O37b extra ~6% per factored W10/11 case (≈14% total beyond O34) gives long d 0.500 (or O36 +11.7% on ld_c4); matched-mt plan 0.499 via O37a 8%. Midpoint meets minimum; ideal is explicitly conditional on stretch gates. Applied.

### [R2-6] Stale long-d gap percentages and arithmetic errors [design_critic, codebase_details, structural] - Severity: Major
*   **Scope:** design Section 6 sensitivity.
*   **Discrepancy:** O34-only 0.552 printed "3.8% short of 0.526 and 8.6% short of 0.500"; correct 4.7%/9.4%. Short-b plan factors omitted O34 proxy on b_c5_w8_odd_t4; with it short-b midpoint 0.502 log/0.517 table.
*   **Suggestion:** PROPOSE FIX
*   **Action:** Corrected percentages; added explicit O34 same-kernel proxy 0.958 for b_c5_w8_odd_t4; recomputed all group values with Python and updated both docs. Applied.

### [R2-7] Measured evidence overstated; cross-run short-a and 2-round probes [design_critic, implementation_readiness] - Severity: Major
*   **Scope:** design E1/E3/E5, Section 6 evidence column, brief.
*   **Discrepancy:** Short-a 0.421 vs baseline 0.514 not interleaved; interleaved probes smaller; 2-round probes under 3-round rule; line "direct wall measurements used for all acceptance estimates" wrong.
*   **Suggestion:** PROPOSE FIX
*   **Action:** Labeled short-a 0.421 as cross-run ratio-to-C and used conservative interleaved proxy 0.439 log/0.472 table; marked 2-round factors provisional P requiring repeat; clarified wall-vs-profile labels; added startup/callgrind invocation notes. Applied.

### [R2-8] O35 policy gate, fallback, help text, fixtures, c/6 w8 risk, RSS range [implementation_readiness, design_critic, structural, codebase_details] - Severity: Major
*   **Scope:** O35, Section 6/7, open risks, brief.
*   **Discrepancy:** Gate wording excluded O35 yet demanded O35's result; fallback inconsistent and ~0.499 not reproducible; help text would remain stale or make four fixtures affected; `c/6 w8 -t 1` risk untested; RSS 12-29 MB range wrong (pair peaks 19-36 MB).
*   **Suggestion:** PROPOSE FIX
*   **Action:** Clarified stage gate requires O35 when approved and 0.525 otherwise; defined O43 as the W8 pair fallback and corrected no-O35 nondefault fallback to ~0.502; added help text update and four fixture scope (diff/RLE verification); added c/6 odd/even 5-round probe and revert >2%; corrected RSS range (19-36 MB pair, 12 MB factored t4). Applied.

### [R2-9] O36 acceptance baseline ambiguous, mechanism vague, missing helpers [implementation_readiness] - Severity: Major
*   **Scope:** O36.
*   **Discrepancy:** ">=5%" ambiguous vs Wave5 baseline or beyond O34; missing split_half_set_w/SplitU33Cache; stale-word note needed.
*   **Suggestion:** PROPOSE FIX
*   **Action:** Set acceptance >=5% beyond O34 (combined >=7.3% vs baseline), added files/ranges `split_half_set_w:6752-7148`, `SplitU33Cache:857-861`, added counters-first mechanism and stale-word invariant, explicit revert condition. Applied.

### [R2-10] O37 sub-experiment bounds/thresholds missing [implementation_readiness] - Severity: Major
*   **Scope:** O37.
*   **Discrepancy:** U33 cache bounds, packing microbenchmark threshold, cache-size gate, and revert metrics undefined.
*   **Suggestion:** PROPOSE FIX
*   **Action:** Specified 512/1024/2048-entry bound (<=~270 KiB/worker) with >=20% hit rate and >=2% wall gate; packing >=3% on named probes; W8 cache 4096/8192/16384 with >=1% wall gate and <=1 MiB/worker; per-sub-experiment gates and revert thresholds. Applied.

### [R2-11] Verification missing pair W6/W7, split W11, portability, dmp, SAFETY [implementation_readiness] - Severity: Major
*   **Scope:** Section 7.
*   **Discrepancy:** Smoke matrix omitted pair W6/W7 and split W11; no exact commands; no cross-target, dmp, or SAFETY audit gate.
*   **Suggestion:** PROPOSE FIX
*   **Action:** Added exact representative la-verify invocations including pair W6/W7 and split W11, portability check commands, `.dmp` round-trip smoke, SAFETY audit, and fixture/help scope. Applied.

### [R2-12] O41/O42 metadata, O37b long-a scope, ordering conflict, wording/nits [design_critic, implementation_readiness, codebase_details, structural] - Severity: Nit
*   **Scope:** multiple.
*   **Discrepancy:** O37b claimed long-a support (all long-a cases split); O41 missing risks and used shorthand names; O42 lacked fields; rank table conflicted with priority/stage; O41 memory gate; Section 15.3 wrong citation; suffix definitions wrong (`_spl`/`_fac` not always explicit); full-run check overstatement; W11 split bits unmeasured; helper cleanup/callgrind invocation; review-iteration "not 0.533"/"both toggles"; long-c sensitivity missing; quick_bench2 syntax/cwd; O38 LookaheadLevel range; exact case names.
*   **Suggestion:** PROPOSE FIX
*   **Action:** Moved O37b to class (d) only; added O41 risks/names/effort and O42 full rejection fields; replaced rank with stage/priority table and explained residual short-a; fixed Section 15.2 citation and rejected-term definitions; corrected suffix and full-run-check definitions; marked W11 unmeasured; corrected helper/cleanup/callgrind descriptions and quick_bench2 syntax/build cwd; added long-c sensitivity; removed "not 0.533"/"both toggles"; standardized case names; corrected line ranges (LookaheadLevel 1009-1105, deepen_single_mode 2145-2204, SplitSideCache 865-882, fetch_successors 1326-1369/fetch_successors_mode 1373-1425). Applied.


## Round 3 Findings & Resolution

**Round 3 reviewers:** design_critic, implementation_readiness, codebase_details, structural+comprehension (all completed)

### [R3-1] Success criteria omitted long (c) and O35 condition for non_default [design_critic, implementation_readiness, structural] - Severity: Major
*   **Scope:** design Section 1, Section 6.
*   **Discrepancy:** Section 1 listed only short b/c and long d as needing stretch; long c midpoint 0.503 also needs stretch for 0.500, and non_default 0.500 needs O35 or O43 fallback.
*   **Suggestion:** PROPOSE FIX; added long (c) and O35/O43 condition to success criteria. Applied.

### [R3-2] Round-count policy conflicted with gates/factors [design_critic, implementation_readiness] - Severity: Major
*   **Scope:** Section 7, E3/O37/O41.
*   **Discrepancy:** Global 5-round rule for <5% conflicted with 3-round gates for 2-3% and 3/4-round factors; O41 1.5% used 3 rounds.
*   **Suggestion:** PROPOSE FIX; new rule: 5 rounds for gains <2%, 3 rounds for >=2%; 2-round probes are provisional P and repeated to >=3; O41/O37 sub-gates aligned (W8 cache >=1% uses 5 rounds; O37a min >=3.2% uses 3). Applied.

### [R3-3] O36 stretch reference and midpoint gates wrong [design_critic, implementation_readiness, structural] - Severity: Major
*   **Scope:** O36, Section 6, open risks.
*   **Discrepancy:** O36 stretch said ~11.7% beyond O34 but that is additional on top of 6% midpoint (~17% total); midpoint 6%/4% exceeded acceptance floor >=5%/no-regression on W12.
*   **Suggestion:** PROPOSE FIX; set minimum gate (>=5% c4, no W12 regression), midpoint gate (>=6% c4 and >=4% W12 beyond O34), stretch >=17% total beyond O34 on c4; aligned all text/concepts. Applied.

### [R3-4] Plan factors not enforced by any acceptance gate [implementation_readiness] - Severity: Major
*   **Scope:** O34/O36/O37/O38/O39 acceptance and Section 7 gate.
*   **Discrepancy:** Several factors (ld_c5_w12 O34 P, b_c5_w8 O34+O37, c_c10_w4/w5/lc_c10 factors, n_c4 6%, O36 W12) were not gated; final gate only required "no group worsens", not <=0.526.
*   **Suggestion:** PROPOSE FIX; added specific O34 thresholds (including b_c5_w8 proxy >=3%, ld_c5_w12 >=8%), O37 b_c5_w8 >=8%, O38 O38a floor and full combined midpoint list including W4/W5/lc_c10/n_c4, O39 W4/W5/lc_c10/n_c4 thresholds, and Section 7 stage exit <=0.526/final <=0.526 targets. Applied.

### [R3-5] O38a lacked independent acceptance/floor; O39 SYM_NONE wrong; O38 gate coverage [implementation_readiness, design_critic, codebase_details] - Severity: Major
*   **Scope:** O38/O39.
*   **Discrepancy:** O38a only had combined gate; O39 referenced nonexistent SYM_NONE and SYM_EVEN branch; combined gate omitted W4/W5 cases; O39 fixed threshold ambiguous.
*   **Suggestion:** PROPOSE FIX; added O38a floor >=2% on named W6/W7 cases; replaced SYM text with actual SYM_ASYM/ODD/EVEN/GUTTER and required same_state_with_path for all modes; fixed O39 threshold >=2% on full named list; added W4/W5/lc_c10/n_c4 to combined O38/O39 gate. Applied.

### [R3-6] O37a min 3% insufficient; O37b cache scope/bound and packing gate wrong [design_critic, implementation_readiness, codebase_details] - Severity: Major/Nit
*   **Scope:** O37.
*   **Discrepancy:** 3% gives 0.5267 >0.526; U33 cache scope W9/10 vs W10/W11 and 2048-entry W11 bound wrong; packing gate allowed regression on other probe.
*   **Suggestion:** PROPOSE FIX; min gate >=3.2% per case, target 8%; cache limited to W9/W10 16-u64 entries (136 B, 2048≈272 KiB/worker), W11 separate 1024 cap; packing gate requires no >1% regression on either targeted probe. Applied.

### [R3-7] O43 fallback arithmetic and missing fallback factors [design_critic, implementation_readiness] - Severity: Major
*   **Scope:** O43, Section 6 nondefault fallback.
*   **Discrepancy:** 0.502→0.500 needs 0.4% group (~3% per W8 case), not O43 >=10%; fallback factors unspecified.
*   **Suggestion:** PROPOSE FIX; listed fallback factors (n_c4 0.94, n_c5 1.0, n_c6 0.90, hybrid 0.751) and added arithmetic; O43 >=3% minimum to reach <=0.500, >=10% kept as comparable replacement gate. Applied.

### [R3-8] Portability, .dmp, and experiment command issues [implementation_readiness, codebase_details, structural] - Severity: Major/Nit
*   **Scope:** Section 7, E0/E3/E4.
*   **Discrepancy:** Portability gate only checked installed targets; .dmp gate lacked case/flags/criteria; experiment commands changed to /tmp then assumed repo root; quick_bench2 syntax field mismatch; toggle defs missing; callgrind/output cleanup claim.
*   **Suggestion:** PROPOSE FIX; portability gate now unconditionally checks all three targets (install/CI or fail); .dmp gate gives W7/W10 cases, `-a 0 -d`/`-l` flow, expected dump filenames, comparison criterion; E0/E3/E4 state repo-root vs /tmp build cwd and toggle bits; callgrind commands/helper status clarified. Applied.

### [R3-9] Remaining arithmetic/terminology/citation nits [design_critic, implementation_readiness, codebase_details, structural] - Severity: Nit
*   **Scope:** throughout.
*   **Discrepancy:** Long-c margin 1.9% vs 4.4%; short-b stretch 0.483/0.498 vs 0.485/0.499; O34 W10/W11 evidence order swapped; `_e` suffix and ambiguous `_fac` example; IQR definition; long-a not served by O37b (fixed); O39/O37 ranges; tables.rs comment 580-581; wrapper recomputes ov11_mask not table11; queue range 200-220 vs 200-226; fetch_successors ranges; LookaheadLevel 1009-1105; deepen_single_mode end 2204; depth_first_core end 2842; look_ahead_fast_factored end 6204; fast_pair end 4300; pair range 2274-2953; schedule(dynamic,1) absent from source; CHANGES 15.2 vs 15.1/14.3; Wave5 lines 86-88; brief factored-probe range; brief nondefault no-O35 Stage-1 vs full-plan fallback; brief ensure share; O37a stage mismatch; O40 gate omitted O40; test-only same_state; unmeasured W11 cache; helper/callgrind details; undefined code terms/RSS/la-verify.
*   **Suggestion:** PROPOSE FIX; corrected all listed citations, definitions, ranges, arithmetic, stage labels (O37a Stage 2), O40 gate (O34+O35+O40), fallback labels, row 0.485/0.499, long-c margin 4.4%, and added glossary terms. Applied.

### Round 3 remaining fixes applied after report write
- `docs/designs/qfind-rust-optimizations-wave6.md:33` packed path scope clarified to `6<=W<=8` at `DEPTH==3`.
- O39 queue accessor range corrected to `queue.rs:200-226`.
- All 2-round provisional markers and 5/3-round thresholds aligned across E3, O34, O37, O41, Section 7.


## Round 4 Findings & Resolution

**Round 4 reviewers:** design_critic, implementation_readiness, codebase_details, structural+comprehension (all completed; no Blockers)

### [R4-1] O37b cache gate unsatisfiable on excluded W11 probe [all four reviewers] - Severity: Major
*   **Scope:** O37 mechanism 2(b).
*   **Discrepancy:** Cache scoped W9/W10 only but gate required >=2% on both W11 `ld_c5_w11_fac_t4` and W10 `ld_c6_w10_fac_t4`; W11 exclusion made gate impossible.
*   **Suggestion:** PROPOSE FIX; W9/W10 cache gate now on `ld_c6_w10_fac_t4` (and optional W9 probe); separate optional W11 cache with 32-u64 entries/1024 cap needs its own >=2% gate. Applied.

### [R4-2] Open Risks misstated midpoint vs ideal long-d requirement [all four] - Severity: Major
*   **Scope:** Section 8 long-d risk.
*   **Discrepancy:** Said midpoint 0.516 needs O37b extra ~6% or O36 ~17%; those move midpoint to 0.500.
*   **Suggestion:** PROPOSE FIX; rewrote "moving midpoint 0.516 to ideal 0.500 needs...". Applied.

### [R4-3] O43 acceptance minimum conflicted with revert threshold [3 reviewers] - Severity: Major
*   **Scope:** O43 acceptance/revert.
*   **Discrepancy:** Acceptance accepted >=3% while revert abandoned below >=10%.
*   **Suggestion:** PROPOSE FIX; keep floor >=3% both cases for ideal, >=10% stretch/replacement target, revert only if <3% or regression. Applied.

### [R4-4] Portability gate weakened in brief/Open Risks [3 reviewers] - Severity: Major
*   **Scope:** brief verification list; design Section 8 portability bullet.
*   **Discrepancy:** Said "installed targets" instead of unconditional all three targets.
*   **Suggestion:** PROPOSE FIX; both now require all three targets, install/CI or fail. Applied.

### [R4-5] Missing adaptive W10/11 cone-vs-split calibration [design_critic] - Severity: Major
*   **Scope:** Section 1.1, Section 2.2 labels, O37b gate/plan.
*   **Discrepancy:** Auto W10/11 high-speed searches can calibrate to split after 400ms (`search.rs:418-429/902-910/1259-1276`), so `ld_c5_w11_fac_t4`/`ld_c6_w10_fac_t4` are not guaranteed cone; track attribution O37b vs O36 depends on actual mode.
*   **Suggestion:** PROPOSE FIX; documented calibration rule and required verification of actual mode (or forced cone kernel probe) before O37b measurement, with split portion attributed to O36. Applied.

### [R4-6] W6 baseline table description wrong [design_critic] - Severity: Major
*   **Scope:** Section 3 finding 6 / O38b.
*   **Discrepancy:** Said `init_half_masks` builds W7/W8 tables; it builds W6..W8 half/evolve/mask tables (`tables.rs:583-702`), and W6 already uses `kronecker_mask_w`. Only W6 bucket-mask/entry data and BFS successor enumeration are missing.
*   **Suggestion:** PROPOSE FIX; corrected starting point and restated O38b artifact as W6 bucket-mask/entry data + BFS enumeration (distinct from rejected runtime cache). Applied.

### [R4-7] Stage-exit gate contradicted stage plan values [implementation_readiness] - Severity: Major
*   **Scope:** Section 7 suite gate.
*   **Discrepancy:** Required every targeted group <= Section 6 midpoint at every stage exit; Stage 1 long-d/matched_mt intentionally above midpoint until Stage 3.
*   **Suggestion:** PROPOSE FIX; defined per-stage gates (Stage 1 O34/O35/O40 + short-a/non-default; Stage 2 adds O38/O37a/O39 + short-b/c/long-c/matched_mt; final all <=0.526, <=0.500 where stretch). Applied.

### [R4-8] Same-session paired baseline procedure unspecified [implementation_readiness] - Severity: Nit
*   **Scope:** Section 7.
*   **Discrepancy:** Required paired baseline but gave no binary path/procedure.
*   **Suggestion:** PROPOSE FIX; added item 6 saving `/tmp/qfind-w5-baseline` and running interleaved Rust-baseline vs new-binary/C-normalized ratios, plus two-pair repeat rule. Applied.

### [R4-9] Dump-smoke command issues [implementation_readiness, codebase_details] - Severity: Nit/Major
*   **Scope:** Section 7 dump gate.
*   **Discrepancy:** Used nonexistent `current/qfind` binary; W10 save run had no timeout/termination.
*   **Suggestion:** PROPOSE FIX; use `./qfind`, wrap save runs with `timeout 5s`/kill after first `State dumped to`, load with `-l <file> -p`, record printed dump paths. Applied.

### [R4-10] O36 issues: W12 4% gate unproven, SplitU33 key/hybrid 0.96 gate [3 reviewers] - Severity: Nit/Major
*   **Scope:** O36 mechanism/effect/acceptance.
*   **Discrepancy:** W12 4% target not supported by cited W12 profile (3.6% miss share); SplitU33Cache keyed by ctx per half (`lookahead.rs:6830`) and setup inside `split_half_set_w:6825-6987`; hybrid 0.96 factor had no gate.
*   **Suggestion:** PROPOSE FIX; noted W12 if ~1% gives long-d ~0.521 still under minimum; corrected SplitU33Cache/SplitSideCache citations; added `n_c7_w10_hyb_t4` >=4% vs O40-only gate for 0.96 factor. Applied.

### [R4-11] O41 5-round rule, O39 stretch gate conflict, fallback arithmetic/Stage-1 gate precision [3 reviewers] - Severity: Nit
*   **Scope:** O41, O39, O43/Section 6.
*   **Discrepancy:** O41 1.5% gate on 3 rounds; O39 n_c4 stretch duplicated 6% combined factor; fallback `0.4%/~3%` conflated; Stage-1 raw 0.5005 vs <=0.500 gate.
*   **Suggestion:** PROPOSE FIX; O41 now full 5-round >=2% (and risks updated; 2-round probe marked P); removed O39 extra n_c4 stretch, leaving combined >=6%; corrected fallback math (~1.2-1.4% per W8 for 0.500, ~3% gives ~0.497); Stage-1 gate <=0.501 pending c18 repeat with target <=0.500. Applied.

### [R4-12] Remaining nits [3 reviewers] - Severity: Nit
*   **Scope:** multiple.
*   **Discrepancy:** Session variation understated (10-20% observed); undefined EGM/RLE/P; O34 class list included (c); O39 revert 5-round vs 3-round; "converted W8 t1 pair peaks" wording; O37b cache/packing width details; `W>=9` non-packed scope (9..12); W8 packed loops named while m!=0; hybrid budget condition wording; O38b W7 gate standalone vs incremental and current `init_half_masks` call wording; profile attribution `c_c7_w7`/`c_c7_w6`; nondefault track labels; evidence note exception; midpoint-only claim excludes already-met groups; brief hybrid second-run attribution.
*   **Suggestion:** PROPOSE FIX; updated session drift to 10-20%, added EGM/RLE/P definitions, O34 classes (a),(b),(d)+fair cache, O39 revert aligned, wording "baseline W8 t1 pair peaks", non-packed scope 9..12 and while loops corrected, hybrid budget wording, O38b relocation call/else citations and incremental gate clarification, `c_c7_w6_odd_t1` profile attribution, full track labels, evidence note exception, brief midpoint wording and hybrid attribution, brief fallback math/portability; plus O41 risks updated to 5-round >=2%. Applied.


## Round 5 Findings & Resolution

**Round 5 reviewers:** design_critic, implementation_readiness, codebase_details, structural+comprehension (all completed; no Blockers)

### [R5-1] O38b W7 gate ambiguous/inconsistent and editorial instruction left [all four] - Severity: Major
* **Scope:** O38b W7/W6 gates.
* **Discrepancy:** Mix of >=10% total, >=8% incremental, 13% stretch, unresolved "clarify whether..." sentence; W6 gate lacked total/incremental baseline.
* **Suggestion:** PROPOSE FIX; single total-reduction metric vs standalone baseline: W7 integrate if >=10% total on `b_c2_w7_odd_t1` and no W7 regression >1% (13% stretch requires O38a/O39 contribution or lower init cost); W6 integrate if >=10% total on at least one of `b_c3_w6_even_t1` / `b_2c5_w6_odd_t1` with no >1% regression on the other (11% stretch requires both). Removed editorial sentence; aligned acceptance/revert. Applied.

### [R5-2] O37b calibration conditional not carried into gates/plan [all four] - Severity: Major
* **Scope:** O37b/O36 acceptance, Section 6 O37 plan.
* **Discrepancy:** O37b 0.92 factor assumed full auto gain even if calibration selects split; no O36 gate for split-selected long-d cases; without factors long-d midpoint ~0.538 misses minimum.
* **Suggestion:** PROPOSE FIX; added pre-Stage-3 calibration-mode check; per case, cone mode -> O37b >=8% factor/gate (forced cone if needed), split mode -> O36 takes >=8% auto-mode gate on that case and O37b factor does not apply; if neither mode meets 8%, midpoint ~0.538 and Stage 3 stops for re-plan. Added to O36 acceptance, O37 acceptance, Section 6, brief Stage 3, Open Risks. Applied.

### [R5-3] Stage-exit gates made conditional/experiment-gated tracks mandatory [implementation_readiness, structural] - Severity: Major
* **Scope:** Section 7.
* **Discrepancy:** Stage 1 required O35 unconditionally; Stage 2 required O38b unconditionally.
* **Suggestion:** PROPOSE FIX; Stage 1 now requires O35 approved-with-gates OR documented rejection/fallback; Stage 2 makes O38b pass-or-drop (drop keeps midpoint); Stage 3 requires calibration decision and O36/O37b gates or replan. Applied.

### [R5-4] O39 acceptance contradicted itself on n_c4 cases [implementation_readiness] - Severity: Major
* **Scope:** O39 acceptance.
* **Discrepancy:** Fixed list required >=2% O39-only on n_c4 while last sentence said ~no extra O39-only requirement.
* **Suggestion:** PROPOSE FIX; clarified O39 fixed >=2% floor also applies to n_c4, while 6% is combined O38a+O39 midpoint only. Applied.

### [R5-5] Non-default factor labels/fallback missing O36 split share [design_critic, codebase_details, structural] - Severity: Nit
* **Scope:** Section 6 nondefault labels, brief fallback text.
* **Discrepancy:** 0.478 label included O37a erroneously; fallback ~0.502 requires O36 0.96 hybrid factor.
* **Suggestion:** PROPOSE FIX; removed O37a contribution from nondefault label and added explicit O36 split-share (0.96 on hybrid) to design/brief fallback. Applied.

### [R5-6] O41 5-round rationale, MB vs MiB, P labeling, split summary range [3 reviewers] - Severity: Nit
* **Scope:** O41/E2/O34/Open Risks/brief.
* **Discrepancy:** O41 said <2% rationale while gate is >=2%; 604 MB decimal vs 576 MiB repository MB; "W8 d2" P label conflated E1 2-round and E3 3-round; 9.9-17.2% split summary omitted official long-d split probes.
* **Suggestion:** PROPOSE FIX; O41 now says 5 rounds is explicit stricter choice at >=2%; memory figures use 576 MiB (~604 million bytes); P provenance clarified (d2 Section 6 factor 0.868 is 3-round, not P); split summary now says short-a 9.9-17.2% and official long-d split 2.4-10.5%. Applied.

### [R5-7] O43 gate wording, W6 half-table qualification, current/qfind path, A1/A2, O40 Files field, brief memory wording, baseline current-qfind [4 reviewers] - Severity: Nit
* **Scope:** O43, Section 3 finding 6, Section 7 dump, terminology/O40, brief.
* **Discrepancy:** O43 "gate" vs stretch; W6 bucket-mask help exists for pair path but not half-table/bucket-mask; `current/qfind` doesn't exist (root `./qfind` is reference binary); A1/A2 undefined before use; O40 lacked Files/functions; brief "most cases 100-800 MB" wrong (many ~12 MB); `_spl` example misattached to W10/11 branch.
* **Suggestion:** PROPOSE FIX; O43 terminology standardized to >=3% keep floor / >=10% stretch/replacement target; W6 sentence qualified to half-table/Kronecker bucket-mask data; dump uses `./qfind` and notes `current/` is source; A1/A2 added to terminology; O40 Files/functions added; brief memory wording narrowed; `_spl` example separated into W>=12 and W10/11 slow auto examples; brief `.dmp` reference uses `./qfind`. Applied.


## Round 6 Findings & Resolution

**Round 6 reviewers:** design_critic, implementation_readiness, codebase_details, structural+comprehension (all completed; no Blockers)

### [R6-1] Short-c/long-c deep stretch lacked any supporting track/gate [design_critic] - Severity: Major
* **Scope:** O38/Section 6 stretch factors.
* **Discrepancy:** 14-15% deep W6/W7 short-c and 10-11% long-c stretch reductions were attributed to O38b, but O38b only covers W7 startup relocation and W6 startup mask prototype; no deep W6/W7 mechanism/gate matched those factors.
* **Suggestion:** PROPOSE FIX; added O44 experiment-gated deep W6/W7 pair-kernel/process stretch track (fuse first-candidate fast_pair path with built1 loop; hoist W7 Kronecker invariants/compact masks; bounded pair-process refinements without rejected caches) with incremental gates >=6% c_c7_w7, >=5% other W6 short-c, >=2% long-c over O38a+O39 midpoint, and sub-change >=2% gates. Section 6 stretch now attributes deep W6/W7 to O44/O39; if O44 misses, short-c/long-c remain midpoint and miss 0.500. Applied; execution table updated.

### [R6-2] Calibration failure arithmetic overstatement and split stretch branch [all reviewers] - Severity: Nit/Major
* **Scope:** O36/O37b/Section 6/Open Risks/brief.
* **Discrepancy:** Said missing 8% factor raises midpoint to ~0.538; one case gives ~0.527, both ~0.538; also split calibration removes O37b cone-only +6% stretch branch, leaving O36 17% branch.
* **Suggestion:** PROPOSE FIX; corrected one-case/both arithmetic and noted split mode removes O37b stretch branch unless O36 meets extra split gain. Applied.

### [R6-3] Calibration verification via run output is invalid; la-verify build/exit-code issues [all reviewers] - Severity: Major
* **Scope:** Section 1.1, Section 7.
* **Discrepancy:** Printed method line shows startup method only and does not reflect later calibration switch; verifier could misclassify. Also `la-verify` build overwrote production binary, and 101 exit code conflicts with release panic=abort (134).
* **Suggestion:** PROPOSE FIX; verification now requires disposable logging or auto-vs-forced-cone comparison only; la-verify builds to isolated `/tmp/qfind-la-verify-target` with `<bin>` defined, exit 0/124 clean and any other status mismatch (101 debug, 134 release abort), production clean release rebuild after smoke. Applied.

### [R6-4] Stage gates still mandatory on conditional/experiment-gated tracks [implementation_readiness] - Severity: Major
* **Scope:** Section 7 Stage 1/2.
* **Discrepancy:** O35 could also be reverted after policy approval for c/6 regression/parity, which fit neither approved nor policy-rejected branch; O38b wording said 10% unlocks stretch rather than integration; O38b drop should remove only stretch factors.
* **Suggestion:** PROPOSE FIX; Stage 1 treats policy-rejected or gate-failure-reverted O35 as fallback/O43 branch; Stage 2 O38b passing 10% unlocks integration, 13%/11% needed for stretch, drop removes only stretch factors. Applied.

### [R6-5] O39 acceptance contradiction, non-default labels, evidence wording, scope labels [implementation_readiness, codebase_details, structural] - Severity: Nit
* **Scope:** O39/O44/Section 6/brief.
* **Discrepancy:** n_c4 fixed >=2% vs "gated only by combined 6%"; nondefault midpoint label still included O37a; evidence notes called resulting group ratios "per-case factors averaging"; stretch label said short-b/c while including long-c; class (c) label ignored `c_2c7_w6_even_t1` being high speed; hybrid first-run attribution still implied switch-only; O38a floor ambiguous "at least"; O38b W6 drop wording.
* **Suggestion:** PROPOSE FIX; clarified O39 floor vs combined; removed O37a from nondefault label; evidence notes use resulting group ratios; stretch label includes long-c; class (c) notes harness exception; hybrid first run labeled O34+O40 combined; O38a floor "each of" four cases; O38b drop removes stretch factors only; O41 MB→576 MiB; W11 E2 wording "no measured conclusion"; glossary definitions for i12/i13/i23 and table11/table22 corrected; current/ path clarified; A1/A2 and O40 files field added; brief parity uses `./qfind`/`current/qfind.c`. Applied.

### [R6-6] O34/O36 combined threshold, O37b calibration gate wording, P labeling, rest [implementation_readiness, codebase_details] - Severity: Nit
* **Scope:** O34/O36/O37b/Section 6.
* **Discrepancy:** Combined >=7.3% only holds at 2.4% O34 factor; P label wording; la-verify temporary target notes; brief "most cases 100-800 MB" wrong.
* **Suggestion:** PROPOSE FIX; conditional combined figure stated; P provenance clarified (d2 factor 0.868 3-round); brief memory narrowed; la-verify target clarified. Applied.


## Round 7 Findings & Resolution

**Round 7 reviewers:** design_critic, implementation_readiness, codebase_details, structural+comprehension (all completed; no Blockers)

### [R7-1] Section 6/Open Risks still attributed deep short-c/long-c stretch to O38b instead of O44 [all four] - Severity: Major
* **Scope:** Section 6 table/sensitivity, O44, Open Risks.
* **Discrepancy:** Table rows/bullets said "O38b stretch factors" for deep W6/W7 and short-c/long-c; O38b only covers startup. O44 listed in execution table as short-b/c deep but no short-b acceptance.
* **Suggestion:** PROPOSE FIX; split stretch assumptions into "O38b startup stretch factors" (b_c2, b_c3_w6/b_2c5) and "O44/O39 deep stretch factors" (short-c deep, b_c4/b_c6, long-c, W4/W5 totals); updated table rows, sensitivity, Open Risks, brief; added O44 short-b deep targets `b_c4_w7_odd_t4`/`b_c6_w7_even_t4` >=1.1% incremental (5-round rule) and corrected execution-table classes to "(b) short-b deep; (c) short-c/long-c deep". Applied.

### [R7-2] O44 acceptance thresholds arithmetically below claimed stretch factors [all four] - Severity: Major
* **Scope:** O44 expected/acceptance, Section 6.
* **Discrepancy:** +6% on c_c7_w7 +0.91 midpoint gives 14.46%, not 15%; +5% on W6 gives 12.6%, not 14%; long-c +2% gives 10.8%/9.8%, not 11%/10%.
* **Suggestion:** PROPOSE FIX; tightened O44 incremental gates to >=6.6% for c_c7_w7 and W6 short-c, >=1.1% for b_c4/b_c6, >=2.2% for lc_c7/lc_c8; updated expected effect/acceptance/concepts. Applied.

### [R7-3] Stage-2 exit omitted O44 pass-or-drop and matched_mt O37a midpoint ambiguity [implementation_readiness, design_critic] - Severity: Major
* **Scope:** Section 7 Stage-2 exit, O37a acceptance.
* **Discrepancy:** O44 omitted from Stage-2 exit; O37a 3.2% floor passed acceptance while midpoint 0.499 needs 8%; Section 7 said "matched_mt midpoint gates" without defining.
* **Suggestion:** PROPOSE FIX; Stage-2 exit makes O44 pass-or-drop (miss keeps midpoint/ideal unmet) and states matched_mt midpoint gate is O37a >=8% per case while 3.2-7.9% records minimum met/midpoint+ideal missed. Applied.

### [R7-4] O36 hybrid gate failure stale fallback/O43 arithmetic [design_critic, implementation_readiness] - Severity: Nit
* **Scope:** O36 acceptance, O43, Section 6 fallback.
* **Discrepancy:** Dropping 0.96 hybrid factor makes fallback ~0.506 requiring ~3.4% per W8 case, not ~0.502/~3%.
* **Suggestion:** PROPOSE FIX; documented conditional fallback (~0.502 if gate passes, ~0.506 if fails), raised O43 keep floor to >=3.4% in failed-gate branch, updated brief. Applied.

### [R7-5] Command/help/fixture nits [all four] - Severity: Nit
* **Scope:** Section 7, E3/E4, O35.
* **Discrepancy:** W11 smoke command lacked `<bin> -r B3/S23`; split/hybrid commands had `...`; `<bin>` used for dump check although defined as la-verify binary; clippy not exact AGENTS command; E4 block didn't define EXP; O35 help update omitted adjacent stale `--lookahead-method` help; E3 stop-7 long-d cases not labeled official; E3 la-verify code named 101 only vs release 134; O44 duplicated committed O38a mask storage; brief line 104 contradictory parenthetical; class wording; stop rules.
* **Suggestion:** PROPOSE FIX; expanded smoke commands, defined `<prod-bin>` for dump checks, added exact clippy commands, added `EXP=` in E4, noted `--lookahead-method` help line, labeled stop-7 official long rules, updated la-verify status text (134 abort/101 debug), removed duplicate O38a mask-storage clause from O44, repaired brief wording, corrected O44 classes, fixed stage exit concerns. Applied.


## Round 8 Findings & Resolution

**Round 8 reviewers:** design_critic, implementation_readiness, codebase_details, structural+comprehension (all completed; no Blockers)

### [R8-1] Template YAML frontmatter (`title: Untitled`, `author: youyang`) contradicted author/title [structural] - Severity: Major
* **Scope:** design doc lines 1-5.
* **Discrepancy:** Auto-inserted frontmatter had Untitled/youyang while body is NNlk05 / Wave 6 Optimization Design.
* **Suggestion:** PROPOSE FIX; removed frontmatter from design doc (and checked brief). Applied.

### [R8-2] Brief misattributed pair 3.934s to explicit factored [structural] - Severity: Major
* **Scope:** concepts_brief.md:72.
* **Discrepancy:** Said explicit factored was 3.934s -> 2.965s; 3.934s is pair auto.
* **Suggestion:** PROPOSE FIX; rewrote "pair-auto is 3.934s and explicit factored is 2.965s (-24.6%)". Applied.

### [R8-3] Brief list of groups already meeting 0.500 self-contradictory [structural] - Severity: Major
* **Scope:** concepts_brief.md:104.
* **Discrepancy:** "Among groups not already <=0.500 (short d, long a, long b, det_t1 already qualify)" listed qualifying groups as examples of non-qualifying.
* **Suggestion:** PROPOSE FIX; rewrote "Excluding short (d), long (a), long (b), and det_t1, which already qualify at baseline...". Applied.

### [R8-4] O35 approved-but-cumulative-miss stage branch undefined; O35 per-case gates too weak [implementation_readiness] - Severity: Major
* **Scope:** O35 acceptance, Section 7 Stage 1.
* **Discrepancy:** O35 per-case gate >=8% allows c18 8-12%, which misses cumulative <=0.501; Stage 1 exit had no branch for approved O35 + cumulative miss.
* **Suggestion:** PROPOSE FIX; tightened O35 with-O34 gates to d2 >=13%, c18 >=14% (matching measured provisional factors), added explicit approved-with-provisional-cumulative-miss branch that continues to Stage 2 with recorded replan, no O35 rollback. Applied.

### [R8-5] O37a 3.2%/8% arithmetic assumed measured O34 0.543, not O34's 3% floor [implementation_readiness] - Severity: Nit
* **Scope:** O37a acceptance/Stage 2.
* **Discrepancy:** At O34 3% floor, O34-only matched_mt ~0.553, so 3.2% O37a gives ~0.535 >0.526.
* **Suggestion:** PROPOSE FIX; binding thresholds are absolute matched_mt <=0.526 minimum / <=0.500 ideal after O34+O37a; 3.2%/8% apply at measured O34 0.543; at O34 3% floor O37a needs >=5% / >=9.6%. Applied.

### [R8-6] O44 sub-change threshold wording conflict; O36 file map incomplete; O35 fixture procedure overgeneralized; W6 half-table wording; ranges; cwd; memory [3 reviewers] - Severity: Nit
* **Scope:** O44/O36/O35/Section3/E3/brief.
* **Discrepancy:** O44 line "each hypothesis >=2%" vs short-b 1.1% exception; O36 missed sync_key 885-891/store 901-937/store_set_masked_relaxed 112-118; O35 fixture procedure told all four files to check ships/depth/RLE; W6 pair-table bucket helpers exist, only half-table/Kronecker data missing; bench_classes check range starts 301; E3 copy setup ran from repo root not /tmp; O35 memory n_c5_w8_d2 baseline 20 MB not 19; brief abbreviations undefined; b_c3_w7 listed as stretch factor though unchanged; help-text conditional wording; O44 classes.
* **Suggestion:** PROPOSE FIX; aligned O44 gate wording with 1.1%/5-round exception; added O36 targets; split search vs help fixture verification; qualified W6 half-table/Kronecker data; fixed range to 301-313; clarified E3 cwd; corrected 20-36 MB range; added Section 1.1 pointer to brief and expanded acronyms; marked b_c3_w7 unchanged; made help/fixture updates mandatory (four files) and split checks; corrected O44 classes. Applied.

### [R8-7] Brief provisional labels/summaries [design_critic] - Severity: Nit
* **Scope:** concepts_brief.md:91-103.
* **Discrepancy:** 2-round long-d split 10.5% and W10 factored 3.6% presented as Supported without provisional label; long-d 0.552 called measured though two factors are P.
* **Suggestion:** PROPOSE FIX; marked both factors provisional P in Supported bullet and long-d O34-only note ("two factors provisional P"). Applied.


## Round 9 Findings & Resolution

**Round 9 reviewers:** design_critic, implementation_readiness, codebase_details, structural+comprehension (all completed; no Blockers; codebase_details found no remaining inaccuracies)

### [R9-1] O35 own-gate vs cumulative-miss branch contradiction [all except codebase] - Severity: Major
* **Scope:** O35 acceptance/revert, Section 7 Stage 1.
* **Discrepancy:** Acceptance required c18 >=14% then gave example "c18 only reaches 8-12%" as passing own gates; measured 13.95% would fail strict 14%; Stage-1 exit mixed approved-with-gates and cumulative-miss branches.
* **Suggestion:** PROPOSE FIX; set with-O34 own gates to d2 >=12%, c18 >=12% (measured 13.2%/14.0% pass; c18 2-round P labeled); separate own-gate failure (<12%, revert/fallback O43) from cumulative miss with own gates met (example both 12.5% -> ~0.503; record provisional cumulative miss and continue Stage 2); Stage-1 exit rewritten into mutually exclusive branches (a)/(b). Revert rule now includes own-gate miss. Applied.

### [R9-2] O44 failure consequences misstate short-b [all except codebase] - Severity: Major
* **Scope:** O44 risks/revert, Section 6, Section 7, brief, Open Risks.
* **Discrepancy:** Claimed O44 miss leaves short-c/long-c at midpoint and omitted short-b; short-b without O44 deep gains is ~0.487 log/~0.501 table (misses conservative ideal), not midpoint.
* **Suggestion:** PROPOSE FIX; O44 risks/revert/Section 6/7/Open Risks/brief now state O44 miss leaves short-c/long-c at midpoint and short-b at ~0.501 table with O38b startup stretch; all affected ideal claims unmet. Applied.

### [R9-3] Stage-2 matched_mt gate contradicting conditional O34 floor [implementation_readiness, design_critic] - Severity: Major
* **Scope:** Section 7 Stage-2 exit.
* **Discrepancy:** Unconditionally said O37a 3.2-7.9% meets minimum; at O34's 3% floor (~0.553) it misses 0.526 (needs >=5%/9.6%).
* **Suggestion:** PROPOSE FIX; Stage-2 exit now uses absolute matched_mt <=0.526/<=0.500 thresholds and explains both measured-O34 (3.2-7.9% meets min, >=8% midpoint) and O34-floor branches. Applied.

### [R9-4] Nit batch: O43 trigger, O38b call-site citation, help policy, P labels, O37a RSS, brief-only profile figures, pointers [3 reviewers] - Severity: Nit
* **Scope:** O43/O38/O36/O35/O37/E3/Section2.3/3/brief.
* **Discrepancy:** O43 trigger only policy rejection vs also gate-failure revert; O38b cited tables.rs:792 definition not search.rs:884-897 call; brief mandated fixing `--lookahead-method` help while design allowed out-of-scope; O35 called 0.868/0.860 both "measured provisional" though only c18 P; O37a larger cache can trigger >10% RSS rule; E3 table lacked a_c8_w12_spl probe though 0.439 anchor assumed 15%; brief-only profile figures (4.70B, BFS 5%, 866M copy, 37.6M loop) absent design; brief "recorded below" pointer and design "task brief" reference unclear.
* **Suggestion:** PROPOSE FIX; aligned O43 trigger to policy rejection or gate/parity/c6 revert; fixed O38b call-site range; made both help lines mandatory in both docs; clarified d2 3-round/c18 2-round P labels; noted O37a 16384 cache may trigger memory rule; documented a_c8_w12_spl interleaved probe assumption explicitly; added the profile figures to design Sections 2.3/3; fixed cross-document pointers. Applied.


## Round 10 Findings & Resolution

**Round 10 reviewers:** design_critic, implementation_readiness, codebase_details, structural+comprehension (all completed; no Blockers; codebase_details no inaccuracies)

### [R10-1] O43 acceptance/revert omitted c/6 w8 probes and parity/la-verify/replay gates [implementation_readiness] - Severity: Major
* **Scope:** O43 acceptance/revert.
* **Discrepancy:** O43 is triggered by O35 revert including c/6 w8 regression, but its gates did not re-run odd/even c/6 w8 or require parity/la-verify/replay/safety.
* **Suggestion:** PROPOSE FIX; added no >2% regression on odd/even c/6 w8 probes and `la-verify` (including W8 pair/t1), replay 341/341, SAFETY/dmp/portability gates; Revert updated. Applied.

### [R10-2] Nits batch [3 reviewers] - Severity: Nit
* **Scope:** O35/O37a/O41/O38b/Section7/brief.
* **Discrepancy:** O35 files omitted params.rs:254-257 help; O35 c/6 exception inconsistent with Revert/Stage7; W8 factored baseline is 14 MB not 12 MB (~8.9% not 10.4% for 16384 cache); W12 fair RSS peaks are 1058/1149 MB not 520-670; O41 omitted params.rs:181-184 stale comment and short/fair W12 no-regression checks; Stage-2 exit contradicted itself on short-b after O44 drop; O37a boundary miss ranges/rounding; O41 memory-gate pronoun ambiguity; future verification commands used /tmp directly instead of /tmp/qfind-rs/; O38b omitted c/3 pair fallback; brief had duplicate assumptions pointer, negative-value wording, provisional Stage-1 qualifier, matched_mt floor/target wording.
* **Suggestion:** PROPOSE FIX; added help lines to O35 files and removed implicit c/6 carve-out; corrected RSS baselines/percentage and memory rule; expanded W12 RSS ranges and O41 acceptance/comment; made O43-boundary/miss ranges exact; clarified O41 vs O37a memory rollback; updated Stage-2 exit short-b text; moved future temp paths to /tmp/qfind-rs/; added `look_ahead_c3_pair_w` c/3 fallback; repaired brief wording/provisional labels/pointers. Applied.


## Round 11 Findings & Resolution

**Round 11 reviewers:** design_critic, implementation_readiness, codebase_details, structural+comprehension (all completed; no Blockers)

### [R11-1] W12 peak RSS range wrong (major codebase claim) [codebase_details, design_critic] - Severity: Major
* **Scope:** O41 risks/Section 7 memory gate.
* **Discrepancy:** Claimed short/long W12 peaks 520-670 MB; E3 short peaks are 299-407 MB (Wave 5 385-661 MB), long ~661 MB, fair 1058/1149 MB; percentage 54-110% wrong.
* **Suggestion:** PROPOSE FIX; stated short ~300-410 MB (Wave 5 385-661 MB), long ~661 MB, fair 1058/1149 MB, +576 MiB ~53-57% of largest fair peaks and 1.5-2x short peaks; memory rule conclusion unchanged. Applied.

### [R11-2] Nit batch [all reviewers] - Severity: Nit
* **Scope:** brief/design.
* **Discrepancy:** Brief used umbrella O37 for matched_mt; short-b O44-miss "misses 0.500" needed table-anchor qualification; sensitivity ~0.521 should be ~0.520; watermark caveat missing early-return condition; O37a memory fallback wording referenced W12 bit change instead of 16384 expansion; O38b 12.6% wording implied 13% met; "eager split only pure split mode" stale wrt calibration probe; O41 comment paraphrase not exact; working tree wording ignored external AGENTS.md modification; `/tmp` helper/log provenance implied still present; Section 7 lacked `mkdir -p /tmp/qfind-rs`; cross-refs `(Section O35)`/`(see Section 6)` wrong; undefined BFS/DFS/TLB/YAGNI/SRE/PGO and "debugability" typo; brief process/factored percentages unscoped; O41 quote paraphrase.
* **Suggestion:** PROPOSE FIX; switched matched_mt references to O37a; qualified short-b ideal miss to conservative table anchor; corrected 0.520; restored AGENTS early-return watermark wording; fixed O37a memory fallback; corrected 12.6% wording; updated eager split note to pure split or calibration probe, never hybrid; quoted params comment verbatim; rephrased working-tree statement around goal-added docs; marked /tmp scripts/logs historical/removed; added `mkdir -p /tmp/qfind-rs`; fixed cross-refs; expanded acronyms and fixed typo; scoped brief percentages; clarified O41 quote. Applied.


## Round 12 Findings & Resolution

**Round 12 reviewers:** design_critic, implementation_readiness, codebase_details, structural+comprehension (all completed; **no Blocker or Major findings**)

### [R12-Nits] Nit cleanup (clean round; nits applied for quality) [all reviewers]
* **Scope:** brief/design.
* **Discrepancy:** W12 O36 sensitivity `~0.521` vs `~0.520`; helper-script provenance contradictory ("remain" vs "removed"); O41 memory percentage decimal/MiB mixing (53-57%, 1.5-2x); brief `O37` vs `O37a`; O37a additive 6.3% vs multiplicative 6.4%; O35 help correction conditional on O35 rejection; O43 `params.rs`/c6 probe wording; Stage 3 final gate "<=0.500 only where stretch gates landed" vs baseline/midpoint-met groups; `look_ahead_c3_pair_w` range 4305-4394 vs 4305-5076 and W7 branches; brief "unmeasured" a_c8_w12_spl wording.
* **Suggestion:** PROPOSE FIX; corrected all: 0.520, removed scripts consistently, 50-54%/1.4-1.9x MiB math, O37a labels, 6.4% kernel work, help fixes standalone/unconditional while search fixtures only on O35 adoption, O43 no params.rs and unconditional c6 probes, final gate covers baseline/midpoint/stretch ideal paths, c3 range corrected, brief wording "not interleaved-probed". Applied.


## Round 13 Findings & Resolution

**Round 13 reviewers:** design_critic, implementation_readiness, codebase_details, structural+comprehension (all completed; **no Blocker or Major findings**; codebase_details no inaccuracies)

### [R13-Nits] Nit cleanup (clean round; nits applied) [all reviewers]
* **Scope:** brief/design/O35/O37/O37a/O43/Section7/Open Risks.
* **Discrepancy:** O35 fixture summaries called four fixtures O35-dependent though help fixes are standalone/unconditional (brief said "review/fix" lookahead help); brief split-gain range overstated vs long-d 2.4-10.5%; Stage-1 gate called target rather than provisional gate vs ideal target; O44 miss summary overgeneralized short-b midpoint; brief O37 vs O37a; O37 attributed long-a help; O37b +6% stretch missing "in cone mode"; Stage-3 calibration replan wording narrower than per-case gate; O43 file list omitted depth2/cache/W8 half-mask ranges; profile attribution function/scope mismatch; W6 artifact inventory self-contradictory; `--split-cache-bits` stale help default omitted; brief suffix glossary omitted `_odd/_even`, `-q/-h`, and ld_c4 explicit flags; Open Risks omitted O39 W4/W5 stretch dependency for short-c.
* **Suggestion:** PROPOSE FIX; aligned help/fixture wording (two help fixtures unconditional; two search if adopted; fix all three stale help lines), corrected split-gain summary, Stage-1 gate/target wording, short-b/O44 miss wording, O37a labels and long-a attribution, cone-mode stretch qualification, calibration replan wording, O43 file ranges, unified profile scope, clarified W6 existing vs missing artifact list, expanded suffix glossary/ld_c4 flags, added O39 W4/W5 dependency. Applied.


## Round 14 Findings & Resolution

**Round 14 reviewers:** design_critic, implementation_readiness, codebase_details, structural+comprehension (all completed; **no Blockers**; codebase_details no inaccuracies)

### [R14-1] Calibration mode recorded too early for Stage-3 gates [implementation_readiness] - Severity: Major
* **Scope:** O36/O37b acceptance/expected, Section 6 O37 plan, Stage 3 exit, Open Risks, brief Stage 3.
* **Discrepancy:** Pre-Stage-3 calibration mode can change once O36 (split miss path) and O37b (cone kernel) are implemented, so mode-dependent factor/gate attribution could use stale mode.
* **Suggestion:** PROPOSE FIX; require re-recording final auto calibration mode on the final O36+O37b candidate build (after either track changes) before gating; forced `--lookahead-method cone`/`split` only for kernel-only attribution; final split mode shifts >=8% auto gate to O36 and removes O37b cone stretch branch; updated all references and brief. Applied.

### [R14-2] Nit cleanup [3 reviewers] - Severity: Nit
* **Scope:** O34/O40 revert, O35 help/comment, O38b gate timing, Section7 formatting, brief/design wording and citations.
* **Discrepancy:** O34/O40 revert didn't handle missed acceptance thresholds; O35 stale comment/help "Larger is faster width 11+" and choose_table_mode W8 comment; O38b gate baseline/Stage-2 order ambiguous; calibration wording; loop range 6029-6035 missed W12 body to 6039; `a_c8` not interleaved-probed; brief O34 factored range 4-5 vs 3.5-5.4%; "task-provided"/"task table" wording; Section7 item 2 >2000 chars; brief A2 "one long W8" vs full case; line325 blanket /tmp claim included patch scripts.
* **Suggestion:** PROPOSE FIX; added missed-gate revert/waiver handling to O34/O40; added stale comment/help items to standalone help correction; fixed O38b gate to a completed Stage-2 candidate containing O38a+O39; updated loop range; corrected brief/design wording/ranges; split Stage 1/2/3 exits into separate sub-bullets; removed disposable patch scripts. Applied.


## Round 15 Findings & Resolution

**Round 15 reviewers:** design_critic, implementation_readiness, codebase_details, structural+comprehension (all completed; **no Blocker or Major findings**; codebase_details one nit only)

### [R15-Nits] Nit cleanup (clean round; nits applied) [all reviewers]
* **Scope:** brief/design.
* **Discrepancy:** Finding 2 split-gain range unqualified; evidence note 0.439 derived proxy including a_c8 assumption; table22 terminology overgeneralized (fallback materializes table22 at lookahead.rs:6109-6113); execution order vs O38b candidate-build dependency; O43 omitted from execution/stage gates and its keep floor depended on O36 hybrid gate; W8 pair t1 la-verify command missing; dump filename shortened `-cblue`; E3 peak MB baseline ambiguity; O44 comparison build should include accepted O38b; W6 mask BFS ordering/replay policy; callgrind path glob mismatch.
* **Suggestion:** PROPOSE FIX; qualified split range, labeled derived proxy, corrected table22 terminology, added priority-not-sequencing note and O43 conditional row, unified O43 keep floor at >=3.5% both cases (worst fallback <=0.500) removing the O36-gate dependency, added W8 pair t1 smoke commands, full `-cblue` path, C/R vs Wave 5 Rust baseline labels, same-candidate with/without-O44 comparison including O38b, W6 ordering/replay gate, and matched callgrind filename pattern. Applied.


## Round 16 Findings & Resolution

**Round 16 reviewers:** design_critic, implementation_readiness, codebase_details, structural+comprehension (all completed; **no Blocker or Major findings**; codebase_details two nits only)

**Clean round:** No Blocker or Major findings were raised. The remaining nits are recorded below as accepted open nits (not blocking) and were not applied after convergence:

- O41 W12 no-regression/RSS audit omits short class-d `d_c5_w12_spl_t4` (default W12 bits also double).
- O43 replay guidance should state the same explicit fixture-approval rule as O38b W6 if W8 pair output ordering changes.
- O44 mechanism wording on hoisting W7 Kronecker state vs read-only `tables.rs` helper list needs a one-line clarification (hoist in pair callers via `kronecker_bkmask_w7_pairs`, no `tables.rs` edit).
- O35 `--split-cache-bits` help correction vs O41 W12 default 22/fixture scope coordination.
- Section 7 could add an explicit git-status/diff check for AGENTS §1 untouched reference directories.
- `.dmp` save runs should confirm the `State dumped to` line/file before loading rather than relying only on `timeout 5s`.
- E3 peak-MB parenthetical `407/299` vs Wave 5 Rust baseline `407/301` wording.
- O36 stale-word rationale wording (word_mask is a non-zero-word mask; preserve semantics or document broadened rule).
- Cross-doc `/tmp` log provenance (brief says logs removed; design cites `/tmp/bench_*.log` / `/tmp/w6_exp_*.log` as sources).
- Duplicate order `8` in execution table (O43 vs O36); brief “eight findings” vs design seven findings; unattributed W10 split-cache probe (should name `a_c7_w10_fac` stop-4); brief Stage-1 fixture wording condition; missing `L0`/`geomean` definitions; Section 6 midpoint wording "stretch add-ons"; brief fallback sentence duplication.

**Loop outcome:** Converged after 16 rounds (the skill cap is 5 rounds; review continued beyond the cap per the user's explicit instruction to review "until the loop passes"). Rounds 15 and 16 were consecutive clean rounds. All Blocker/Major findings from rounds 1-14 were fixed and verified; the three documents (`concepts_brief.md`, `docs/designs/qfind-rust-optimizations-wave6.md`, `goldfish_review_report.md`) remain the only goal deliverables. No production Rust source, benchmark script, C reference, or reference directory was modified by this review. (`AGENTS.md` carries an external working-tree modification from outside this review and was left untouched.)
