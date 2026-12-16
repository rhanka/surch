# Surch Global Plan

Updated 2026-12-16 for the CPU lot sequence merged through PR #48, PR #49
and PR #51 (`89f893a`): Lot 0b served-path accounting, Lot 6a verified
per-block postings visitor and Lot 4a certified lexical range column, with
Lot 6b (PR #50) parked as a draft. Base-images packaging, Elasticsearch 7
write-surface and bench-script portability work stand as recorded through
PR #45 (`df87a22`), and CPU Lot 5c/5d merged on 2026-12-15 as PR #41
(`f4451bd`). Earlier track entries retain their original evidence.

This is the live conductor plan for Surch. It tracks the repo by the
official tracks A-E and points to branch-level plans under `plan/`.

Rules for maintaining this file are in `AGENTS.md`. This file is the
global status source; branch files carry executable detail.

## Tracking Rules

- [x] Track reporting follows A-E:
  - A: perf / optimisation
  - B: test automation / perf reporting
  - C: ops / packaging / snapshots
  - D: matchID
  - E: infra K8s / poc-k8s
- [x] Branch-level plans live under `plan/*.md`.
- [x] `% reste` is derived from unchecked leaf checkboxes in this file
  plus the referenced branch plan when finer detail exists.
- [ ] Keep this file updated whenever a branch status, merge status, or
  delivery gate changes.

## Conductor Iteration Contract

This section answers the operational problem observed on 2026-05-20:
single-threaded status loops advanced too little per user turn.

- [ ] At the start of each non-trivial iteration, select a batch with at
  least two independent executable leaves when the worktree allows it.
- [ ] Dispatch up to four parallel agents only when ownership is
  disjoint; keep immediate blocker work local to the conductor.
- [ ] Give every dispatched agent an explicit leaf target expected to
  close at least one checkbox in a branch plan, or to unblock a run that
  closes one.
- [ ] Before final reporting, integrate agent output, run the relevant
  gates, and update the branch plan plus this file if the global state
  changed.
- [ ] If an active thread cannot advance by roughly 10% of its cited
  branch plan in one iteration, report the blocker as a concrete
  missing artefact, run, approval, or dependency instead of returning a
  soft status.

## Branch Index

- [x] `main`: current integration branch.
- [x] `wp/a-optim`: Track A long branch, head `30a7b32`;
  delivered lots tracked in `plan/wp-a-optim.md` (closed at `c5980ad`,
  branch kept for history). Track A perf is **rouvert** for follow-ups
  in `plan/wp-a-perf-followups.md`: TREC-COVID bulk scaling, skip
  lists on the codec path, next Block-Max WAND step, and the
  historical A-replay-1/2/3 line (delegated to
  `plan/perf-replay-wp-a-algo-ledger.md`).
- [ ] `wp/b-test-auto`: Track B long branch, head `65fc759`;
  detailed plan: `plan/wp-b-test-auto.md`.
- [ ] `wp/c-ops`: Track C long branch, head `2625edd`;
  detailed plan: `plan/wp-c-ops.md`.
- [ ] `wp/d-matchid`: Track D long branch, head `9e0e6b3`;
  detailed plan: `plan/wp-d-matchid.md`.
- [ ] `main` infra lane: Track E lives on `main` for now;
  detailed plan: `plan/main-infra.md`.
- [ ] Objective F (scientific perf write-up): lives on `main`;
  detailed plan: `plan/wp-f-perf-paper.md`.
- [ ] MVP matchID (owner order 2026-11-15): Surch replaces Elasticsearch
  in matchID on a node half the memory; lives on `main`; detailed plan:
  `plan/mvp-matchid.md`. This is the priority line.
- [ ] Search CPU and execution: completed lots are on `main` through
  `89f893a`, including Lots 0b, 6a and 4a; Lots 5c and 5d merged on
  2026-12-15 as PR #41 (`f4451bd`), Lot 6b is parked as draft PR #50, and
  PR #39 stays draft. Detailed plans:
  [CPU per request](plan/cpu-per-request.md) and
  [search execution](plan/exec-lot.md).
- [ ] Packaging base images: merged on `main` through PR #42 and PR #45,
  with the bench-driver stage and the next digest still open. Detailed
  plan: `plan/base-images.md`.
- [ ] Elasticsearch 7 write compatibility: PR #43 merged on `main`, PR #44
  open on a persistence format change. Detailed plan:
  `plan/es7-write-compat.md`.

## MVP matchID - Priority Line (2026-11-15)

Exit criteria agreed with the matchid session: 29.3 M docs under cgroup
caps 4.5 GiB memory and 1 CPU core, `deces_v2` parity gate vs ES 8.6.1,
search p95 and bulk-link throughput measured against ES under the same
caps, S3 restore time and artefact size measured.

- [x] L0 — Plans refreshed (`plan/mvp-matchid.md`).
- [ ] L1 — Fuzzy / `function_score` / `range` / `geo_distance` served from
  the index instead of a full document scan (blocker).
- [ ] L2 — `deces_v2` contract and ES 8.6.1 oracle gate.
- [ ] L3 — 29.3 M campaign under the target caps, ES vs Surch.
- [ ] L4 — Monthly reload path (build → S3 → restore rename → alias).
- [ ] L5 — Double run / multi-engine bench with matchid (owner order
  2026-11-15: ES, Postgres, DuckDB, Surch; byte-identical responses).
- [ ] L6 — Persistent index: Surch restarts empty today (blocker).
- [ ] L7 — Lucene score parity for the byte-identical bar: f32 ES 8.6.1
  `LegacyBM25Similarity` (keeps `(k1+1)`), Lucene boolean sums, fuzzy
  blended rewrite, `function_score`, Java-float `_score` text — on branch
  `worktree-agent-a3c9adc9e9b4682ab` (`07264ec`, not merged); ES gate
  (`docs/wp-d-matchid/l7-score-parity-gate.md`) and tie-order reindex open.
- [x] Migration blockers found by the matchID replays fixed on main:
  out-of-window date prefixes (PR #29, `55c56be`) and keyword field sort
  (PR #30, `1fd9812`); run E done (Surch memory floor 1536 MiB vs ES
  6144 MiB), its aggregation killer fixed (PR #32, `b3b79e2`); candidate
  image with matchid (`plan/mvp-matchid.md`).
- [ ] Owner target from 2026-12-13, measured on the real mix: at least
  2x Elasticsearch throughput within SLO at equal resources, or a
  smallest qualifying envelope priced at no more than 0.5x Elasticsearch
  using vCPU and GiB costs. Either path requires per-route p95 at or below
  Elasticsearch, zero parity gaps and zero OOMs. The previous 1.2x
  thresholds remain the A/B stop thresholds.

## Track A - Perf / Optimisation

Lot 5d walks postings term-at-a-time for scored fuzzy disjunctions and is
open as PR #41. Lot 5c reproduced the expensive fuzzy-only shape, with 73%
of CPU spent probing postings. Lots 0b, 6a and 4a then merged through
`89f893a`: served-path accounting, a verified per-block postings visitor,
and a certified lexical column for restricted ranges, while Lot 6b stays a
parked draft. The [CPU plan](plan/cpu-per-request.md)
records the ordered follow-ups, measurements and release benchmark gate.
Track A needs decomposition before a remaining percentage can be
calculated: the open leaves span the Lot 5d merge gate, the E3-E10
execution queue, P1a, P2, P3 and the historical Lot 4 replay, so no
percentage is published here. Older P2/P3 external gates are still
grouped together.

Surch ingested the **full 171 k TREC-COVID corpus `1.54x` faster than
OpenSearch**
(`56 s` vs `87 s`), reversing the `13.9x` OpenSearch advantage
pre-Lot-1 (`~17.8x` Surch bulk speedup). **Lot 2 skip lists
improved Surch search-latency tail `p95 -13% / p99 -18%`** on the
matchID INSEE workload (isolated in
`2026-05-25-insee-lot2-skiplists-K8s`).

Lot 3 paired K8s perf-proof shows Surch hot path -21/-22/-12/-30 %
p50/p95/p99/max vs pre-FoR `c01b0a2`; runbook + numbers under
`docs/ops/bench-reports/2026-05-20-A-lot3-paired-K8s/`. The durable
axis-by-axis performance state is tracked in
`docs/ops/bench-reports/track-a-performance-ledger.md`. Active
follow-ups live in `plan/wp-a-perf-followups.md`; the cumulative
historical replay line lives in
`plan/perf-replay-wp-a-algo-ledger.md`.

### Current CPU and execution work

- [x] PR #34 (`fb05b83`) merged CPU Lot 1 and Lot 0: cost-led conjunction
  and per-phase counters.
- [x] PR #35 (`827b1aa`) merged CPU Lot 2: scoring without whole-term
  decode and with attested document frequency. The owner ordered merge
  ahead of the closure check, which subsequently returned GO.
- [x] PR #36 (`3159c71`) merged E1 and E2: bounded executor, queue
  admission with Elasticsearch-compatible 429, and abandoned queued
  searches dropped. Closure check later returned GO. `47f387d` set the
  `bounded_search` initializer to reconcile PRs #35 and #36.
- [x] PR #38 (`a7c9e56`) merged E8a after three review rounds: bounded
  parallel `_msearch` items, item and envelope 429, count and byte limits
  on waiting envelopes, and a protected single-search slot. Its `took`
  includes queue wait as in Elasticsearch 7, resolving the PR #36
  follow-up. Details are in the [execution plan](plan/exec-lot.md).
- [x] Measure CPU on 26 slow and 62 median matchID query bodies at
  28.9 M docs. Fuzziness plus prefix fell from 1097–1161 ms on main to
  279 ms with Lot 1 and 27 ms with Lots 1 and 2. The median sample mean
  was about 26–33 ms depending on host load. See the
  [CPU evidence](plan/cpu-per-request.md#evidence) for all families.
- [x] PR #48 (`1de2930`) merged CPU Lot 0b, served-path accounting: the
  `surch_search_path_total{path}` counter and its fallback reasons record
  which path served each request, while the per-phase counters stay behind
  `SURCH_PHASE_METRICS`, default off. The first version cost 10-17% on the
  range and `.raw`-sort families; with `SURCH_PHASE_METRICS` unset, the
  served path is back at main level on the 26 slow requests (main
  80.8/86.1/87.2 ms against 83.1/76.5/81.6 ms). Attribution put postings
  decode plus canonical validation at the top, and showed that most
  `rawsort` requests are served by the score-sorted path
  (`topk_exact_bool`), not by the keyword-sort path.
- [x] PR #49 (`b906f67`) merged CPU Lot 6a, a verified per-block postings
  visitor with the canonical check fused into the block walk and streamed
  doc-id unions. DeepSeek review GO and a Muse Wonder full review GO. The
  26 slow requests fell from 75.9/76.6/75.4 to 55.6/55.3/56.0 ms (-27%),
  range plus `rawsort` from 161 to 104 ms (-36%), fuzziness plus `rawsort`
  from 122 to 93 ms (-24%), and the median sample from 19.4/19.9 to
  16.4/16.5 ms (-16%).
- [x] PR #51 (`89f893a`) merged CPU Lot 4a, a certified lexical
  `RangeOrdinalMap` answering a restricted range from the `.raw` column.
  Muse review returned NO-GO on a P0 false negative, because the
  certificate did not validate the `.raw` column itself after a RAM merge;
  `61fce7d` fixed it and the Muse closure returned GO. Range plus
  `rawsort` fell from 113/107/106 to 86/78 ms (about -20%), with the
  median sample neutral.
- [x] Cumulative sequence since `main` `9c182b0`, release images over the
  28.9 M-document `deces` bench volume at 1 CPU, cgroup CPU per request in
  alternated ABBA passes with 920/920 response parity against `main` on
  the load corpus: the 26 slow requests went from about 80 to about 52 ms
  of CPU, and the median sample from about 19.6 to about 17 ms.
- [ ] PR #41 merges CPU Lot 5d on `lot5c-fuzzy-profile`: term-at-a-time
  postings walk for scored fuzzy disjunctions, round 2 sharing one block
  directory per term and segment and releasing batch cursors on fallback.
  GPT review returned NO-GO on round 1 for a memory P1, then closure GO
  on round 2 together with a DeepSeek closure GO; CI green. Release
  harness CPU 603.9 -> 38.3 ms, and the partial ABBA (2 of 4 passes, host
  load 33-47) shows mean CPU 27.3 -> 20.7 ms. Merge is gated on the full
  ABBA with host load and the 920-case parity, both of which need the
  bench index copied to the kiri Docker engine (host moved to kiri, copy
  throttled to 20 MB/s, alone under `~/.kiri/fleet.lock`, gated on at
  least 62 GB free).
- [ ] PR #39 (draft, Lot 5/5b) is superseded by Lot 5d; close it after
  PR #41 merges.
- [ ] PR #50 (Lot 6b) stays a parked draft: after two fixes (quadratic
  merges, then a dense threshold silently lowered to `N/512`) it gains 9%
  on the slow fuzziness plus `rawsort` shape (91 to 83 ms) but regresses
  the traffic-weighted median family fuzziness plus prefix plus `rawsort`
  by 3% (17.9 to 18.5 ms) against Lot 6a, so it is not merged.
- [ ] Follow up on the unbounded fuzzy filter in `function_score` and
  permissive segment merge with corrupt source segments.
- [ ] Complete E3–E7, E8b, E9 and E10 in the execution plan; that queue is
  unchanged since PR #38.
- [ ] Lot 3: an explicit score request keeps scoring observable on a
  field-sorted path, while a sort-only request skips it.
- [ ] Lot 4b: ordinal top-K on the Lot 4a certified lexical column, which
  now answers restricted ranges (`89f893a`).
- [ ] Design CPU Lots 3 and 4b in the ChatGPT web lane (GPT-6.2 Extra
  High) now that Lots 6a, 4a and the parked 6b carry measurements, then
  run release A/B/B/A with host load recorded and the next matchID VM
  benchmark.
- [ ] Remove the flaky time bound in `search_cost_led_tests.rs`,
  `reopened_disk_scoring_skips_dense_required_postings`.
- [ ] latf harness: read `surch_dbg_range_regime_total` so a bench run
  reports which range regime (`ordinal` or `source_verify`) serves a
  restricted shape.

### Earlier performance work

- [x] Land scalar top-K finalization: `5081cc7`.
- [x] Land lazy `_source` hydration for scored top-K: `3157afb`.
- [x] Land MaxScore/WAND skipping for OR-match top-K: `ed76014`.
- [x] Extend WAND to `multi_match` and drop stale postings builders:
  `65ccfbe`.
- [x] Land Block-Max WAND per-128 max contribution skipping:
  `e38bf91`.
- [x] Land per-index LRU search response cache: `644f62b`.
- [x] Share stored document sources: `4e9405a`, merge `f910094`.
- [x] Replace nested term map with FST term dictionary:
  `c5f3155`, merge `0800f98`.
- [x] Persist per-block stats next to postings:
  `b680232`, merge `6df877d`.
- [x] Add memory metrics and `GET /_surch/stats`:
  `b8ed2bc`, merge `7caf339`.
- [x] Publish historical paired reference baseline in
  `docs/ops/bench-reports/2026-05-16-vs-os-2.17.1/README.md`.
- [x] Add codec block metadata helper:
  `6f56fd2` on `main`, `30a7b32` on `wp/a-optim`.
- [x] Align `surch-index` block metadata sizing with the codec source of
  truth: `2da9249` makes `BLOCK_SIZE` derive from `FOR_BLOCK_SIZE`.
- [x] Finish runtime wiring from encoded FoR postings metadata into the
  search execution path: `df3b0aa`.
- [x] Refresh memory baselines after the FST / shared-source / FoR
  sequence: `2026-05-19-insee-10k-k8s/` (post-FoR) +
  `2026-05-20-A-lot3-paired-K8s/` (paired before/after).
- [x] Follow-up Lot 1 — TREC-COVID bulk scaling closed by
  `367acdc` (incremental `append_to_index`); proof in
  `docs/ops/bench-reports/2026-05-24-ndcg-gate-incremental-bulk-K8s/`,
  Surch TREC-COVID bulk `1001.95 s -> 179.86 s` (`~5.6x` speedup),
  Surch/OpenSearch ratio `13.9x slower -> 2.06x slower`.
- [x] Follow-up Lot 1.5 closed by `8a5150f` / promoted as
  `docs/ops/bench-reports/2026-05-24-ndcg-gate-lot1.5-ram-K8s/`.
  `_refresh` drops the live `PostingsBuilder`; logical free works
  but system RSS recovers only `268 MiB` (`5859 -> 5591 MiB`) due
  to glibc default allocator inertia — addressed by new Lot 1.7.
- [x] Follow-up Lot 1.6 closed by `2e4361e` / promoted as
  `docs/ops/bench-reports/2026-05-24-ndcg-gate-lot1.6-K8s/`.
  Deferred FST term-dictionary build off the bulk path: TREC-COVID
  Surch bulk `139 -> 56 s`, **Surch now `1.54x` faster than
  OpenSearch**; RSS peak `3424 -> 2156 MiB`. NDCG unchanged.
- [x] Follow-up Lot 1.7 closed by `b9f6636` / promoted as
  `docs/ops/bench-reports/2026-05-24-ndcg-gate-lot1.7-jemalloc-K8s/`.
  Switched the Surch global allocator to jemalloc
  (`tikv-jemallocator` 0.6) +
  `MALLOC_CONF=background_thread:true,dirty_decay_ms:0,muzzy_decay_ms:0`.
  Surch RSS peak `5591 -> 3424 MiB` (`-39 %`), Surch RSS final
  `5591 -> 1382 MiB` (`-75 %`), bulk TREC-COVID
  `189 -> 139 s` (`-26 %` allocator bonus).
- [x] Follow-up Lot 2 — Skip lists on the codec FoR path
  (`d73c862`, leapfrog AND). Search-latency gain isolated via a
  paired `insee-bench` (control `b9f6636` vs `d73c862`, same
  jemalloc stack) promoted as
  `docs/ops/bench-reports/2026-05-25-insee-lot2-skiplists-K8s/`:
  Surch tail `p95 -13% / p99 -18%`, p50 flat, NDCG unchanged.
- [x] Follow-up Lot 3 — Next Block-Max WAND step (MaxScore
  block-leapfrog via Lot 2 skip lists). Landed + correctness-proven
  (ranking bit-stable, `ci` green), but **latency-neutral on
  INSEE 10k** (posting lists too short); promoted as
  `docs/ops/bench-reports/2026-05-25-lot3-bmw-skiplist-K8s/`. Kept,
  not claimed as a latency win — benefit regime (large corpora)
  needs a latency harness (Objective F F-gap-4).
- [ ] Follow-up Lot 4 — Historical A-replay-1/2/3 promotion, owned by
  `plan/perf-replay-wp-a-algo-ledger.md`.
- [x] Record a current perf + quality guardrail for the complete hot path:
  `docs/ops/bench-reports/track-a-performance-ledger.md` summarizes
  search latency, bulk, quality, RSS/memory, disk, and SLO axes with
  deltas and missing proof called out explicitly.
- [x] Start the cumulative non-rewrite Track A replay line:
  `perf-replay/wp-a-algo-ledger` commit `2100976` creates
  `plan/perf-replay-wp-a-algo-ledger.md`; K8s run `26193166785`
  promoted the first current-main replay report under
  `docs/ops/bench-reports/2026-05-20-A-replay-current-main-insee-K8s/`.
- [x] Define the required Track A replay proof protocol: K8s is
  mandatory for final replay verdicts, each compared ref needs at least
  three successful repetitions, and promoted reports must preserve image
  tags, pod/cluster configuration, monitoring diagnostics, run ids,
  artifacts, and repeated-run aggregation.
- [x] Preserve failed/invalid replay attempts in the trace: K8s runs
  `26200481514` and `26201223312` are documented as diagnostics only
  and do not count toward the required 3/3 final repetitions.
- [x] Promote the first post-wait-loop-fix current-main repetition:
  `ci-k8s` run `26202012197` on
  `ac558e6d08c7566f8cbc0b96c56a5b943eb1ae79`, artifact
  `7126271947`, report
  `docs/ops/bench-reports/2026-05-21-A-replay-current-main-insee-K8s-rep1/`.
- [x] Close the stable current-main repeated group on
  `61a13f871f810c98379375f2c94a10bbc696ac6e`: K8s runs
  `26202652997`, `26203320060`, and `26204062094` passed with
  artifacts `7126549971`, `7126727126`, and `7126979242`; report
  `docs/ops/bench-reports/2026-05-21-A-replay-current-main-61a13f-insee-K8s/`.
- [ ] Keep future Track A optimisation commits tied to a promoted perf
  report and an update to the Track A performance ledger.
- [ ] P1a — `bool.must` direct single-pass exact : route stricte de deux
  `match` vers le scoring fusionné `must`, sans élargir le chemin `should`.
  Plan et gates externes : `plan/p1a-bool-must-direct.md`.
- [ ] P2 — parcours checked des postings disque et multi-segments, avec
  repli intégral sur erreur, `df` global et compteurs de blocs. Développement
  livré localement, correction de revue de robustesse et harnais de mesure
  contrebalancé intégré localement ; le protocole apparie désormais la
  configuration CPU observée plutôt que de figer une taille d'hôte impossible
  avec ses caps mémoire. Les quatre phases chaudes restent fail-closed ; cold
  est diagnostique, le steal est local à chaque phase et le ratio de blocs est
  un résultat distinct de la validité. P3 remplace localement les trois copies
  résidentes par des digests BLAKE3-256 de pages de `TermEntry` et répertoire,
  avec repli checked intégral ; ses gates externes mémoire/latence restent
  ouvertes. Le harnais P3 prépare désormais le témoin match sur des `NOM`
  disjoints, avant tout bool, et conserve les états P3/mémoire/cgroup par
  phase ; la prochaine preuve reste la campagne externe A/B/C. Gates externes
  détaillées dans `plan/p2-segmented-postings.md`.
  La correction versionnée de re-revue verrouille la bijection des neuf runs,
  la matrice du gate et le smoke v4 ; toute publication reste bloquée jusqu'à
  la gate externe. Le smoke v4 a néanmoins révélé un arrêt avant mesure sur
  une variable locale non liée; Fix4 sépare les déclarations, corrige aussi
  le tableau replay vide sous Bash 4.3 et versionne la régression du vrai
  pilote sans Docker/VM, mais ne vaut pas encore une CI ni un smoke externe
  vert. Le job CI de Fix4 a échoué avant le smoke : son checkout
  `fetch-depth: 1` ne contenait pas les SHA A/B/C que le vrai pilote archive.
  Fix5 reproduit ce code 1 muet dans un clone superficiel, demande désormais
  l'historique complet au seul job P3 et imprime les diagnostics capturés ; la
  CI externe de ce correctif reste requise. Le pin C demeure `d0accd6`, donc aucune fraîcheur jemalloc
  issue de HEAD n'est revendiquée par la campagne contractuelle. La réduction
  M3 est ratifiée dans `.remote/p3-campagne-plan.md` : seules RSS/RssAnon et
  cache fichier sont décisionnels; jemalloc reste diagnostique.

## Track B - Test Automation / Perf Reporting

Reste estime: 0% (Lot 4 closed; bonus paired-RSS replay closed via
`docs/ops/bench-reports/2026-05-23-ndcg-gate-7Gi-RSS-K8s/`).

- [x] Bench plumbing exists:
  `scripts/bench/run-pair.sh`, `scripts/bench/rss-sample.sh`,
  `make bench-*`, `make report`, `artillery_bench`, `bench_report`.
- [x] Promoted historical SciFact paired baseline exists:
  Surch `NDCG@10 0.6576`, reference `0.6537`;
  Surch `Recall@10 0.8100`, reference `0.8033`.
- [x] Promoted BAN Paris 25k baseline exists:
  Surch `p50 0 ms`, `p95 20 ms`, `max 20 ms` vs reference
  `20 / 108 / 108 ms`.
- [x] `ec31e69` emits `summary.md` plus stable `summary.json`
  (`surch.bench.summary.v1`); `6a1fe89` fixes rustfmt.
- [x] `bd00e9e` adds promoted human output via `--promote-dir`:
  `summary.md` stays local, promoted reports write `README.md`, and
  `summary.json` remains the agent/CI machine contract.
- [x] BAN HTTP Surch/Elasticsearch reports now emit
  `surch.bench.ban_http.v1` and are rendered by `bench_report` into
  human Markdown plus `summary.json`.
- [x] BAN HTTP CLI now presents the paired path as Surch/Elasticsearch:
  `--elasticsearch-url` is the documented flag and `--opensearch-url`
  remains only a legacy alias.
- [x] BEIR `ndcg-gate` now emits a promoted diagnostic report:
  `docs/ops/bench-reports/2026-05-20-ndcg-gate-K8s/`
  from GHA run `26157480132`.
- [x] Add paired RSS reporting for Surch vs Elasticsearch.
  - [x] Wire RSS peak/final into the K8s Track A replay artifact family
    before any A-replay memory-layout report claims a memory win.
- [x] Diagnose the TREC-COVID quality blocker before making it an
  acceptance gate.
  - [x] `61a13f8` makes the TREC-COVID script fail closed on HTTP
    errors and keeps bulk chunks below Surch's 16 MiB request cap; old
    run `26157480132` was a false green with hidden 413/400 curl
    failures.
  - [x] Rerun `26202629281` on `61a13f8` failed closed as intended:
    no 413 remained, but a remaining HTTP 400 stopped the gate before a
    summary could be published.
  - [x] Instrumented `ndcg-gate` run `26203362568` isolated
    `missing source line after \`index\` action` on chunk `bulk.0000`
    (split-by-byte cut between an `index` action and its source);
    `ff0d31c` rewrites the bulk chunker in awk on pair boundaries and
    `26266507485` confirms the HTTP 400 chain is fixed.
  - [x] Memory ceiling walked from 512 MiB to 4 GiB (OOM moved
    chunk 3 -> 16 -> 19 of ~21) then resolved by the node pool
    upgrade + Surch `7Gi` container cap in `d9cac15`: `ndcg-gate`
    run `26304471549` ingests the full 171 k corpus end-to-end in
    ~30 min (`conclusion=success`, artifact `7167929039`).
  - [x] Promoted `docs/ops/bench-reports/2026-05-22-ndcg-gate-7Gi-K8s/`
    with the full SciFact + TREC-COVID cross-engine numbers and
    cross-linked the Track A performance ledger Bulk + Quality rows.
    TREC-COVID is now a real cross-engine baseline (Surch NDCG@10
    `0.4750` vs OpenSearch `0.4902`, Surch trails by `-3.1%`),
    SciFact stays the active acceptance gate.
- [ ] Bonus: replay `ndcg-gate` on `b9faefe` (RSS sampler wired) to
  drop `RSS: not captured by current harness` from the Track A
  ledger SciFact / TREC-COVID rows.
- [x] Quota-unblocked `ndcg-gate` was dispatched and promoted
  (`poc-k8s` live quota `1500m/1Gi`, `4500m/6Gi`; run
  `26157480132`).

## Track C - Ops / Packaging / Snapshots

Reste estime: ~20% (base: 22 open leaf checkboxes of 102 across this file,
[wp-c-ops.md](plan/wp-c-ops.md), [base-images.md](plan/base-images.md) and
[es7-write-compat.md](plan/es7-write-compat.md); this file alone reads 3 of
23). Lots 1-4 of the snapshot and release line are closed on `main`; Lot 4
(`75a7b35`) ships `scripts/verify-release.sh` and
`docs/ops/release-verification.md` to replay signing + SBOM + image GHCR
verification fail-closed from a release tag. The image base, the
bench-driver stage and the Elasticsearch 7 write surface are the open
leaves.

- [x] PR #42 (`54cfa38`) puts the `runtime` image on the owner's hardened
  base `ghcr.io/rhanka/base/cc:glibc`, pinned by digest from
  `rollout.json` `current.cc.digest` and running as `USER 65532`; `dev` and
  `bench-dev` publish on `main` pushes, `latest` and semver on `v*` tags,
  and `sha-*` tags are unchanged. Image 13 MiB against 17 MiB for the
  distroless base; smoke A/B over 5 000 documents and 200 fuzzy searches
  kept hits, ids and scores identical with equivalent time and RSS. The
  rule lives in `docs/ops/base-images.md`. DeepSeek review GO.
- [x] PR #45 (`df87a22`) makes the four bench scripts busybox-safe
  (`$EPOCHREALTIME`, `/proc` `VmRSS`, `LC_ALL=C`, NDCG awk reduction
  without libm, constants at `1e-15`), which prepares the bench-driver
  move to `base/toolbox-bash`. DeepSeek review GO.
- [ ] Move the bench-driver stage onto `base/toolbox-bash` once the
  base-images pipeline publishes it (after `rhanka/base-images` PR #6:
  toolbox plus `bash >= 5` and `libgcc`).
- [ ] Bump `base/cc` to the next `rollout.json` digest in a separate
  commit.
- [x] PR #43 (`cbbee40`) gives document writes Elasticsearch 7
  auto-generated ids: `_bulk` index/create and `POST /{index}/_doc`
  without `_id` receive a 20-character time-based URL-safe base64 id,
  while update and delete without an id fail with
  `action_request_validation_exception`. DeepSeek review GO, and no impact
  on matchID `deces` indexing, which sets `_id` to the UID.
- [ ] PR #44 unifies the Elasticsearch 7 response shape across every
  document write and persists real `_version`/`_seq_no` (META format 5,
  reads format 4 and older). A 1 000-item explicit-id `_bulk` response
  grows `+211 %` in bytes for `+6.8 ms` wall. CI green; GPT review pending
  on the persistence format change.
- [x] Docker, Helm, release, signing, and SBOM work landed.
- [x] Snapshot and SLM work started on `wp/c-ops`.
- [x] SLM policy API merged on `main`.
- [x] `0a4ca02` refreshes snapshot/packaging plans against repo state.
- [x] `b14ca94` replaces stale `_pending_` workpackage rows with
  shipped SHAs.
- [x] `92a8ed9` covers and implements SLM `retention.max_count`
  pruning for successful snapshots.
- [x] SLM `retention.expire_after` now prunes expired successful
  snapshots while `min_count` preserves the newest snapshots.
- [x] S3/MinIO snapshot/restore e2e coverage landed on `main`:
  `b929dff` swaps the mock for MinIO and `d409cf3` bounds container
  startup.
- [x] The MinIO e2e test now requires `SURCH_MINIO_E2E=1` plus Docker;
  default `cargo test --workspace` skips the testcontainer path after
  GitHub run `26193965044` showed runner-side MinIO startup could hang.
- [x] Finish snapshot REST coverage.
  - [x] `GET /_snapshot/{repo}/_all` lists every snapshot in the
    repository using the same `snapshots: [...]` envelope as
    unitary snapshot GETs.
  - [x] `POST|GET /_snapshot/{repo}/_verify` round-trips a probe
    blob and returns the ES `{"nodes":{"local":{"name":"surch"}}}`
    envelope.
  - [x] `GET /_snapshot/_status` and `GET /_snapshot/{repo}/_status`
    return the ES `{"snapshots": []}` empty envelope (synchronous
    take model, no in-flight snapshots).
  - [x] `GET /_snapshot/{repo}/{snap}/_status` and
    `GET /_snapshot/{repo}/_all/_status` emit the ES per-snapshot
    `state` + `shards_stats` + per-index `indices` envelope.
- [x] Finish restore coverage.
  - [x] `POST /_snapshot/{repo}/{snap}/_restore` refuses to restore over
    an existing live index with `400 snapshot_exception` and an explicit
    `already exists` reason.
- [x] Finish remaining SLM retention behavior beyond `max_count`.
- [x] Release verification reproducible from CI artefacts: `75a7b35`
  ships `scripts/verify-release.sh` (tag-driven, fail-closed) and
  `docs/ops/release-verification.md` covering sha256 + minisign +
  cosign + SBOM CycloneDX + image GHCR runtime/bench.
- [x] Preserve a minimal path to inspect failing snapshot runs.

## Track D - matchID

The current [MVP plan](plan/mvp-matchid.md#december-performance-qualification)
records run G, two merged matchID fixes and the next Elasticsearch VM
comparison; runs H and I carry the CPU, throughput, `_msearch` and
tie-equivalent parity state below. Track D needs decomposition before a
remaining percentage can be calculated across the MVP and Phase 4 queues.

The Elasticsearch 7 write surface is read here only for its matchID
impact: PR #43 auto-generated document ids leave `deces` indexing
untouched because matchID sets `_id` to the UID, and PR #44 must be
re-checked against the same path before it merges. See the
[write-compat plan](plan/es7-write-compat.md).

B1 oracle phase closed. Phase 4 widening is tracked in
`plan/wp-d-matchid-phase4.md`. A10 write-time
sub-field fan-out landed (`0ea5218`+`3e764d7`+`f9470a5`) and kept
matchID parity (b1-oracle `26404122287`: 30/30, 0 divergence,
promoted as `docs/ops/bench-reports/2026-05-25-b1-oracle-A10-ES861-K8s/`).
Remaining Phase 4 lots: A1/A13 multi-field + edge_ngram, A7 runtime
dates, A2 geo widening, A5 scoring widening, A6/A13 keyword-prefix,
A12 composite (consuming A10's `.raw`/`.norm` in sort/agg), B2
deces_v2. Tracked in that file.

- [x] PR #33 (`692a7b4`) merged on GPT review GO. The whole-index
  constant-score shortcut serves the empty `function_score` shape with
  `min_score: 0`, aggregations and hits. At 28.9 M docs, the OOM at 44 s
  became HTTP 200 in 108 ms. Frozen Surch reference parity was 920/920.
- [x] PR #40 (`e90f0b9`) merged on GPT review GO. Bounded fuzzy source
  verification fixed a case with Elasticsearch 0 hits and Surch 1.
  Each direct `should` counts once toward `minimum_should_match`.
  The 920-case frozen Surch reference stayed unchanged, and median CPU
  was down 4%, within noise. Elasticsearch parity is a separate gate.
- [x] PR #43 (`cbbee40`) auto-generated document ids have no matchID
  impact: `deces` indexing sets `_id` to the UID.
- [ ] Re-check PR #44 (`_version`/`_seq_no` persisted in META format 5)
  against the `deces` indexing path before it merges.
- [x] Run G, cold VM pass: traffic-weighted Surch/Elasticsearch CPU was
  0.60 at 2.5 CPU / 8 GiB and 0.54 at 2 CPU / 4 GiB. Surch had zero OOMs
  at 2 CPU / 2 GiB. The warm passes are invalid because the harness left
  the response cache enabled.
- [x] Run H (`f4451bd`, before the CPU lot sequence): Surch/Elasticsearch
  CPU was 0.44 warm and 0.52 cold at P1, and 0.19 warm and 0.40 cold at
  P2. Closed-loop P1 throughput was 40 req/s for Elasticsearch against 95
  for Surch (`x2.38`), warm p95 `/search` at P1 fell from 109 to 76 ms,
  and `_msearch` matched rows per CPU-second were 9.5 for Elasticsearch
  against 12.9 for Surch, so `x1.36` leaves the `x2` target unmet.
- [x] Run I (`5e240ce`): full reindex ran at 15 325 documents/s against
  13 239 for Elasticsearch with zero OOMs, `total_diff` 0 and zero score
  differences. Tie-equivalent parity was 291/292; the single miss is
  index 9, the first tie group cut by `from`, so it is probable but
  unverified. Strict parity stays indicative only, and the decision is
  that tie-equivalent parity is the reference parity.
- [ ] Re-measure `_msearch` bulk matching on `main` `89f893a` with a
  matchID run, against the `x2` target that run H left at `x1.36`.
- [ ] Compare nested `minimum_should_match`, low-selectivity fuzzy and
  bulk CSV `_msearch` shapes in the next cache-disabled matchID VM run.

- [x] A10 write-time sub-field fan-out (`.raw`/`.norm` stored at
  index time) landed; B1 parity preserved (b1-oracle 30/30). The
  query-side consumption (sort/agg on `.raw` without source-scan)
  is the A1/A12 follow-up.

- [x] Intake flow exists under `docs/wp-d-matchid/incoming/`,
  `decisions/`, and `gap-analysis.md`.
- [x] Replay fixtures exist under `tests/matchid_compat/`.
- [x] `3cdac1f` implements `bool.must_not`.
- [x] `e532a08` syncs gap-analysis with A3 and B1 replay state.
- [x] B1 replay executes all 30 requests against Surch HEAD.
- [x] `e8aca54` documents the `deces_v1` Elasticsearch oracle
  gate and human `summary.md` output.
- [x] The `deces_v1` Elasticsearch oracle gate is now an executable
  script with a local `--dry-run`, so the external run no longer depends
  on copying Python out of Markdown.
- [x] Execute the Elasticsearch 8.6.1 oracle gate and refresh fixture
  expectations from that reference, not Surch:
  `ci-k8s` run `26192816780` PASS, 30 requests, 0 skipped,
  0 divergence; promoted report
  `docs/ops/bench-reports/2026-05-20-b1-oracle-ES861-K8s/`.
- [x] Keep `docs/wp-d-matchid/gap-analysis.md` in sync with the
  Elasticsearch 8.6.1 oracle replay and document remaining parity gaps.
- [x] Clean the active matchID docs so B1 and the swap guide point at
  Elasticsearch 8.6.1 as the live oracle; OpenSearch 2.17 remains only
  historical/client-compat context.
- [x] Historical note: `ci-k8s` run `26136585015` targeted the obsolete
  pre-correction oracle image; it is no longer the active matchID target
  and must not be used as final D parity proof.

## Track E - Infra K8s / poc-k8s

`ci-k8s` retired on 2026-11-16. The GitHub runner hosts `es-oracle`,
and the matchID session carries heavy benchmarks on the VM bench.
Kapsule serves matchID production. The [infra plan](plan/main-infra.md)
records the VM diagnostics and preserves historical Kubernetes evidence.

- [ ] Support executor E10 qualification under open load on the matchID
  VM bench. Capture cold-pass `io.stat` and include 2 CPU / 2 GiB as
  specified in the [matchID plan](plan/mvp-matchid.md#december-performance-qualification).

### Process and workstation rules

- [x] Owner rule (2026-12-10): Codex is reserved to tkm. Surch build lanes
  use DeepSeek flash, or Muse Ember outside freezes; reviews go through
  the ChatGPT web queue or a read-only DeepSeek pass as the merge gate.
- [x] Owner rule (2026-12-16): a code review is done by another model
  family than the one that built the lot. When the merge-gate reviewer
  shares the builder's family, another family reviews instead.
- [x] Host incident (2026-12-13 around 22:2x): dm-crypt without TRIM
  saturated the disk. Fleet rule since then: one heavy kiri job at a time
  under `~/.kiri/fleet.lock`, with `timeout --foreground` and stdin from
  `/dev/null`; cargo lanes run under a 400 % CPU quota with
  `RUST_TEST_THREADS=4`.

### Historical Kubernetes evidence

- [x] Former infra surface included `.github/workflows/ci-k8s.yml`,
  `deploy/k8s/jobs/` and `docs/ops/k8s-ci.md`.
- [x] Recent `main` fixes hardened burst-bench failure handling and PVC
  bootstrap.
- [x] `23e60b8` makes `ci-k8s` fail fast when the expected GHCR image
  is missing.
- [x] `ci-k8s` run `26038117579` failed in 16s instead of the prior
  30m timeout pattern; `ci` run `26038398172` was green.
- [x] `5c25463` aligns image handoff on `sha-<full commit SHA>` across
  `docker-build.yml`, `release.yml`, `ci-k8s.yml`, and `make bench-k8s`;
  missing-image errors now print the exact remediation command.
- [x] Docker builder toolchain aligned with the Cargo.lock MSRV floor
  (`rustc >= 1.91.1`) after `docker-build` run `26057290880` exposed
  the stale `rust:1.88` base image.
- [x] K8s Job manifests now consume the same `sha-<full commit SHA>`
  image tag that `docker-build.yml`, `ci-k8s.yml`, and `make bench-k8s`
  verify before dispatch.
- [x] `ci-k8s` run `26058595173` proved the image tag reaches K8s and
  uploaded
  `k8s-bench-ndcg-gate-236980c600a60c40a8f28e2c433558c59ec5d5f7`.
- [x] `ci-k8s` wait logic now fails early on pod phase `Failed`,
  terminal container waiting / terminated reasons, and non-zero
  container exits.
- [x] Runtime blockers from `26058595173` are diagnosed: the distroless
  Surch runtime image cannot run `/bin/sh` as a benchmark driver, and
  the reference engine sidecar needs a compatible per-container security
  context.
- [x] Docker build now publishes a separate shell-capable benchmark
  driver tag `bench-sha-<full commit SHA>` next to the distroless
  runtime tag.
- [x] `docker-build` run `26063701483` proved the runtime image still
  publishes, then failed the new bench-driver stage because
  `.dockerignore` excluded `scripts/bench/scifact-ndcg.sh`.
- [x] `.dockerignore` now re-includes only
  `scripts/bench/scifact-ndcg.sh` from the ignored scripts tree, so the
  bench-driver stage can copy the K8s SciFact gate script.
- [x] `docker-build` run `26064128510` published both runtime and
  bench-driver images for `6a493e0`.
- [x] `ci` cargo-test job is now fail-closed with `timeout-minutes: 20`
  after run `26193965044` exposed an open-ended testcontainer hang.
- [x] `ci-k8s` run `26064198159` proved the published GHCR runtime and
  bench-driver images are pullable by K8s, and `ndcg-driver` reached
  benchmark execution then exited `0` after reaching the report-write
  path.
- [x] The next K8s blocker is diagnosed: regular engine sidecars kept
  the Pod running after the driver completed, so the Job timed out at
  30 min despite benchmark execution.
- [x] `scifact-ndcg.sh` now uses a writable temporary bulk NDJSON when
  the BEIR corpus mount is read-only and fails closed on shell, `jq`, or
  `curl` errors.
- [x] `ndcg-gate` and `insee-bench` use the bench driver tag for
  scripts/tools while keeping `surch-api` on the runtime image.
- [x] `ndcg-gate` and `insee-bench` now declare Surch and the reference
  engine as restartable init-container sidecars, so the Job can complete
  when the benchmark driver exits.
- [x] The reference engine sidecar declares its own `1000:1000`
  security context instead of inheriting the Surch runtime user.
- [x] `make bench-k8s` prints both the runtime and bench driver image
  tags before dispatch.
- [x] `f6687db` added a shell/tar-capable bench driver path plus an
  `ndcg-gate` summary output; `docker-build` run `26066037314` and
  `ci-k8s` run `26066084990` proved the images and Job completion path,
  then exposed that post-completion `kubectl cp` cannot be the only
  report collection path.
- [x] `09d1f15` reconstructs benchmark summaries from marked driver
  logs for both `ndcg-gate` and `insee-bench` when direct `/reports`
  copy is unavailable after container termination.
- [x] `docker-build` run `26066406292` published both runtime and
  bench-driver images for `09d1f15`.
- [x] `ci-k8s` run `26066458910` completed `ndcg-gate` with
  `SuccessCriteriaMet=True`, `Complete=True`, and artifact
  `k8s-bench-ndcg-gate-09d1f15dedb3e176ae6a9d5f89ef49100496776f`
  containing `ndcg-gate.summary.md` and `ndcg-gate.bench.json`.
- [x] `ci-k8s` now samples `kubectl top` during the wait loop after run
  `26200481514` showed post-completion pod metrics can be unavailable;
  that run is a K8s smoke, not a final A-replay repetition.
- [x] `ci-k8s` run `26201223312` diagnosed the next wait-loop edge:
  `insee-bench` produced a benchmark summary, live pod samples, and
  final `SuccessCriteriaMet=True` / `Complete=True`, but the workflow
  false-failed on expected restartable init-container sidecar exits
  after the benchmark driver exited `0`.
- [x] When a Job pod reaches `phase=Succeeded`, `ci-k8s` now waits for
  `condition=complete` before evaluating terminal sidecar exits, keeping
  the early failure checks without masking a successful Job.
- [x] Re-run `insee-bench` after the sidecar-completion wait-loop fix:
  runs `26202012197`, `26202652997`, `26203320060`, and `26204062094`
  uploaded benchmark summaries, Job conditions, pod diagnostics, and
  live pod metrics samples; `26202012197` is a single-repeat
  diagnostic, and the final repeated Track A group is the stable
  `61a13f8` triplet.
- [x] `ci-k8s` served as the standard heavy-run target: the paired
  `ndcg-gate` run promoted as
  `docs/ops/bench-reports/2026-05-23-ndcg-gate-7Gi-RSS-K8s/`
  produces summary, bench JSON, paired RSS envelopes
  (`surch.bench.rss.v1`), Job conditions, pod describe, live metrics
  samples, and cluster events in a single artifact reconstructed
  from driver-log markers after Job completion.
- [x] Apply the Surch tenant quota bump from `poc-k8s` HEAD `980d58d`
  to the live cluster: quota now reads `requests.cpu=1500m`,
  `requests.memory=1Gi`, `limits.cpu=4500m`, `limits.memory=6Gi`.
- [x] Always publish run diagnostics and artefacts on failure.
- [x] Provide a shell-capable benchmark driver image/stage for
  `ndcg-gate` and `insee-bench`.
- [x] Move the reference engine sidecar to a compatible per-container
  security context.
- [x] Verify on GitHub Actions that a published GHCR image reaches
  `ndcg-gate` benchmark execution after the runtime fixes.
- [x] Verify on GitHub Actions that the restartable sidecar manifests
  report Job `Complete=True`.
- [x] Turn `make bench-k8s` into a real entry point.

## Objective F - Scientific perf write-up

Reste estime: ~10% for the current Track A/F5 readout (F1/F2/F4/F5
closed for the available workloads; remaining proof is the 28M `deces`
scale run plus any future historical toggles that the paper chooses to
claim). Goal: turn the replayed Surch optimisation evaluations into a
publishable scientific article. Detailed plan + gap analysis:
`plan/wp-f-perf-paper.md`.

- [x] Feasibility assessed and current Track A/F5 readout finalized as
  an engineering performance report. Recent lots are cleanly
  K8s-isolated, the available workloads have multi-rep confirmation
  where final claims are made, and caveats are explicit.
- [x] F1 — methodology section shipped: `docs/paper/methodology.md`
  (system under test, environment, workloads, metric schemas,
  SLO/quality guardrails, fairness controls, isolation protocol,
  the single-run limitation, reproducibility).
- [x] F2 — 3-rep re-runs DONE for the available workloads:
  ndcg-gate bulk+RSS+quality (`2026-05-25-F2-ndcg-3rep-K8s/`: Surch
  TREC-COVID bulk median `70.96 s` non-overlapping vs OS `109.73 s`;
  RSS `2168 MiB ±0.5%`; NDCG bit-stable) and insee-bench latency
  (`2026-05-25-F2-insee-3rep-K8s/`: Surch median
  `1.5/4.1/8.4/40.6 ms` vs OS `4.0/12.2/26.3/223.1 ms`, `2.7–3.1x`
  faster).
- [~] F3 — historical optimisation isolation switched from impossible
  old-SHA replay to forward toggles on `perf-isolation`: WAND/MaxScore,
  LRU cache, top-K/lazy hydration measured; remaining historical family
  only matters if the final paper claims those optimisations one-by-one.
- [x] F4 — additional workloads delivered for the first draft:
  TREC-COVID large-corpus latency harness, 3-rep latency report, hits
  equivalence probe, and BEIR NFCorpus/FiQA quality widening.
- [x] F5 — Track A article/reporting readout assembled in
  `docs/paper/draft.md` with four-axis scorecard, optimisation
  trajectory, rendered SVG figures under `docs/paper/figures/`, caveats,
  and final A+F5 performance summary.
- [ ] F6 — next scale proof: run full `deces` 28M indexation ES/Surch
  and report duration, throughput, RSS, final doc count, and failure
  mode under the same no-cheat rules. **Preflight 2026-06-01**:
  direct dispatch is blocked because matchID `surch-eval-perf.yml`
  is still a 1.36M/dev workflow (`FILES_TO_PROCESS=deaths.txt.gz`,
  dev bucket, no expected-count/RSS/failure-mode gate). Last safe
  1.36M proof: matchID run `26704547454` (`surch-eval`
  `25894cf8`) shows Surch bulk `90.33 s` vs ES `120.40 s`;
  engine p50 `1.1 ms` vs ES `2.4 ms`; tail still behind
  (`p95/p99` Surch `10.7/14.1 ms` vs ES `5.7/8.2 ms`). Required
  before 28M: patch matchID workflow/script for full/prod inputs,
  fail-closed `docs == count == expected_count`, RSS capture,
  human `summary.md`, machine JSON artifacts, and a runner/remote
  shape that is not the default 2-vCPU GitHub runner.

## Delivery Finalities

- [ ] Track A finality: measurable search/index performance gains
  without quality regression.
- [ ] Track B finality: replayable, comparable benchmark reporting with
  explicit SLO verdicts.
- [x] Track C finality: release and snapshot paths verified end to
  end. Release verifier `scripts/verify-release.sh` shipped in
  `75a7b35`; snapshot REST + SLM retention + S3/MinIO restore
  e2e all on `main`.
- [ ] Track D finality: matchID parity proven against Elasticsearch 8.6.1,
  not only Surch HEAD.
- [ ] Track E finality: GitHub oracle runs and matchID VM benchmarks
  preserve diagnostics for parity and heavy-load qualification.
- [~] Objective F finality: current Track A/F5 readout is publishable as
  an engineering performance report for the available workloads; the
  remaining frontier is the 28M `deces` scale proof before claiming full
  production-scale parity.

## Hors-track maintenance

- [ ] Dependabot demo deps: 4 moderate alerts on
  `demo/package-lock.json` (Svelte / @sveltejs/kit / svelte / cookie,
  all `scope: development`). The Surch crates carry no open alert.
  Fix as an isolated commit on `demo/`, not a Track A-E item.
- [x] Legacy `plan/00_AUTONOMOUS_PORTAGE_EXECUTION.md` (dated
  2026-05-04, predates the A-E track split) archived under
  `archive/plan/`.
