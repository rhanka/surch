# CPU per Request Plan

- Primary track: A - perf / optimisation. Track D owns matchID parity
  and the paired VM campaign.
- Branch: `main` through CPU Lot 7, PR #55 (`6f21b85`).
  PRs #39 and #50 are superseded experiments.
- Ownership: SearchEngine owns conjunction and scoring, StorageEngine
  owns postings and segment merge, and APIServer owns request-level
  instrumentation. The matchID session owns the VM campaign.

## Finality

Meet the owner's 2026-12-13 target of 2x better than Elasticsearch on the
real matchID workload at the agreed SLO.

## Scope

Search CPU from candidate selection and fuzzy expansion through postings,
scoring, aggregation, hydration and serialization. Use query shapes and
aggregate measurements from the 28.9 M document disk-backed corpus.

## Out of scope

Executor and admission work is tracked in [exec-lot.md](exec-lot.md).
Snapshot and reload work is tracked in [mvp-matchid.md](mvp-matchid.md).
Evidence is limited to query shapes, counts and timings for real traffic.

## Lots

- [x] PR #33 (`692a7b4`) adds a whole-index constant-score shortcut for
  aggregations with hits. The deces-backend shape with empty
  `function_score`, `min_score: 0` and aggregations returned HTTP 200
  in 108 ms at 28.9 M docs. The previous main OOMed at 44 s. Frozen
  Surch reference parity was 920/920.
- [x] PR #34 (`fb05b83`) delivers Lot 1, cost-led conjunction, and Lot 0,
  per-phase counters.
- [x] PR #35 (`827b1aa`) delivers Lot 2, scoring without whole-term decode
  and with attested document frequency.
- [x] PR #40 (`e90f0b9`) bounds source verification by `max_expansions`.
  The previous unbounded fuzzy match re-admitted a document in a case
  where Elasticsearch returned 0 hits and Surch returned 1. Each direct
  `should` clause contributes at most once to `minimum_should_match`.
  Frozen Surch reference parity was unchanged across 920 cases. Median
  CPU was down 4%, within measurement noise.
- [x] PR #48 (`1de2930`) delivers Lot 0b, served-path accounting. The
  `surch_search_path_total{path}` counter and its fallback reasons record
  which path served each request, while the per-phase counters stay
  behind `SURCH_PHASE_METRICS`, default off. The first version cost
  10-17% on the range and `.raw`-sort families; with `SURCH_PHASE_METRICS`
  unset, the served path is back at main level on the 26 slow requests
  (main 80.8/86.1/87.2 ms against 83.1/76.5/81.6 ms). Attribution put
  postings decode plus canonical validation at the top: a range plus `rawsort`
  request walks 2 549 terms and 2.7 M postings to keep 63 k documents,
  and validation costs 50-65% of decode. It also showed that most
  `rawsort` requests are served by the score-sorted path
  (`topk_exact_bool`), not by the keyword-sort path.
- [x] PR #49 (`b906f67`) delivers Lot 6a, a verified per-block postings
  visitor with the canonical check fused into the block walk and streamed
  doc-id unions. DeepSeek review GO and a Muse Wonder full review GO. The
  26 slow requests fell from 75.9/76.6/75.4 to 55.6/55.3/56.0 ms (-27%),
  range plus `rawsort` from 161 to 104 ms (-36%), fuzziness plus
  `rawsort` from 122 to 93 ms (-24%), and the median sample from
  19.4/19.9 to 16.4/16.5 ms (-16%).
- [x] PR #51 (`89f893a`) delivers Lot 4a, a certified lexical
  `RangeOrdinalMap` that answers a restricted range from the `.raw`
  column. Muse review returned NO-GO on a P0 false negative: the
  certificate did not validate the `.raw` column itself after a RAM
  merge. `61fce7d` fixed it and the Muse closure returned GO. Range plus
  `rawsort` fell from 113/107/106 to 86/78 ms (about -20%), with the
  median sample neutral.

- [x] PR #41 (`f4451bd`) delivered Lots 5c/5d. The profile below led to
  term-at-a-time postings walks for scored fuzzy disjunctions.
  - [x] Round 1 walked postings term-at-a-time and was rejected: GPT
    review returned NO-GO on a P1 memory finding.
  - [x] Round 2 shares one block directory per term and segment, and
    releases batch cursors on fallback. GPT closure GO and DeepSeek
    closure GO; CI green.
- [x] PR #52 (`b326c37`) dropped the wall-clock bound from
  `reopened_disk_scoring_skips_dense_required_postings` and recorded #41.
- [x] PR #53 (`631a416`) delivered Lot 6b. The adaptive fuzzy union
  chooses a strategy per expansion set and keeps clauses below the dense
  threshold (`max_doc / 32`) off the bitmap. This replaces PR #50, whose
  slow-case gain (91 to 83 ms) came with a median-family regression
  (17.9 to 18.5 ms). Those timings describe the discarded variant.
- [x] PR #54 (`77f8027`) delivered Lot 3. Field sorts skip unused scoring
  and preserve score consumers including `track_scores`. Parsing now
  retains `missing`, `mode` and `unmapped_type`. D2 resolved the remaining
  sort options in PR #59.
- [x] PR #55 (`6f21b85`) delivered Lot 7. When `minimum_should_match`
  requires every `should`, the conjunction starts with the cheapest side.
  The original hydration idea is deferred (under 1% with serialization).

### Follow-ups

The [finalisation plan](finalisation.md) owns the active queue. D2
(#59, `b186880`) bounded fuzzy verification in `function_score.functions[].filter`.
The [execution plan](exec-lot.md) records the merges of A2 (#62,
`d328736`), A3 (#65, `30c85e8`) and A3b (#66, `1c965ad`).
C1 merged in PR #56 (`61255bb`), making segment merges fail closed on
corrupt inputs.
A4 remains open until the production-hour replay yields per-route p95.
Lot 4b ordinal top-K is a candidate only if field sorts dominate the profile.

The [VM record](mvp-matchid.md#december-performance-qualification)
includes the next owner replay via matchID PR #155.

- [ ] latf harness: read `surch_dbg_range_regime_total` so a bench run
  reports which range regime (`ordinal` or `source_verify`) serves a
  restricted shape.

## Gates

- [ ] Qualify the owner's “2× better than ES” criterion on the frozen
  release. Path A requires ≥2× maximum sustainable throughput at equal
  CPU and RAM. Path B requires a minimum qualifying envelope costing
  ≤0.5× ES including vCPU and GiB. L’s 3.12× P1 saturation supports
  path A. Sustainable load and minimum cost remain unverified.
- [x] Demonstrate ≥2× matched rows per CPU-second on the VM `_msearch`
  sample. L reached 2.22×. B1 and E1 still require confirmation with
  concurrent CSV traffic and backend acceptance counts on the release.
- [ ] Require each route's p95 ≤ ES, zero unexplained parity gaps, zero
  OOMs and no SciFact NDCG@10 or Recall@10 regression. The old 1.2×
  thresholds remain A/B stop thresholds.

## Evidence

CPU per request is container cgroup CPU measured on release images with
28.9 M docs, a disk-backed layout and warm runs. The CPU lot sequence
since `9c182b0` ran at 1 CPU in alternated ABBA passes and kept 920/920
response parity against `main` on the load corpus. The
[matchID plan](mvp-matchid.md#december-performance-qualification)
records the separate VM comparisons. The local volume was deleted at the
disk threshold on 2026-12-18. Use `es-oracle` and the matchID VM for
parity gates.

- [x] Replay 26 slow matchID bodies and measure CPU per request in milliseconds.

  | Query shape | Main | Lot 1 | Lots 1 and 2 |
  |---|---:|---:|---:|
  | Fuzziness and prefix | 1097–1161 | 279 | 27 |
  | Deep pages | 1021–1207 | 304 | 30 |
  | `should` on `.raw` | 526–627 | 296 | 52 |
  | Fuzziness and `should` on `.raw` | 806–874 | 489 | 141 |
  | Range and sort | 574–598 | 450 | 178 |

- [x] Replay 62 real median bodies sampled in proportion to GET traffic.
  Mean CPU was about 26–33 ms depending on host load. The dominant family,
  fuzzy + prefix + sort (52% of the mix), used about 19–27 ms of CPU per
  request, with fuzzy expansion accounting for about 40%. Serialization
  and hydration together used less than 1%.
- [x] Lot 5c (`989e2d9`): reproduce the fuzzy-only shape at 534.6 ms CPU
  in the harness versus 420–470 ms in real traffic. Postings probes took
  73% of CPU across 60 M probes, 300 per document and 99.2% empty.
- [x] Track the 920/920 result as non-regression against a frozen Surch
  reference. The Elasticsearch parity gate requires a paired oracle run.
- [x] Lot 5d release harness, same fuzzy disjunction shape: 603.9 to
  38.3 ms CPU, round 2 inside noise.
- [x] Lot 5d full kiri ABBA superseded the two-pass estimate of −24%.
  Mean CPU fell 26% with 920/920 parity (`f4451bd`).
- [x] Cumulative sequence from `9c182b0` through `89f893a`, release images over the
  28.9 M-document `deces` bench volume at 1 CPU, cgroup CPU per request in
  alternated ABBA passes, response parity against `main` on the load
  corpus 920/920: the 26 slow requests moved from about 80 to about 52 ms
  of CPU, and the median sample from about 19.6 to about 17 ms.
- [x] VM runs J (`89f893a`) and K (`77f8027`) bracket Lots 6b and 3
  together. P1 throughput relative to ES moved from 3.04× to 2.92×,
  warm CPU ratios from 0.38 to 0.39 at P1 and 0.20 to 0.21 at P2,
  and `_msearch` rows per CPU-second from 1.89× to 1.87×. Both had
  292/292 tie-equivalent parity. Neither run isolates a single lot.
  K used 14.67 s vs ES 27.50 s across six batches. At equal matched
  rows the 2× bar requires ≤13.75 s, about 6.3% less Surch CPU.
- [x] Lot 7 local release ABBA on kiri against `77f8027`, 1 CPU,
  28.9 M documents. CPU fell 33% on 292 generated `_msearch` bodies
  and 36% on nested MSM. Median and slow-26 samples were neutral.
  Frozen Surch parity was 920/920.
- [x] Compare Lot 7 VM run L (`6f21b85`) with K (`77f8027`).
  Surch `_msearch` CPU fell 14.7% (14.67 to 12.51 s) while ES used
  27.50 then 27.75 s. Matched rows per CPU-second
  reached 21.0 vs ES 9.5 (2.22×, up from 1.87×). P1 saturation reached
  122.9 vs ES 39.4 req/s. Warm Surch/ES CPU ratios fell to 0.34 at P1
  and 0.17 at P2. Tie-equivalent parity held at 292/292 with zero OOMs.

## Merge status

- [x] PRs #33, #34 and #40 merged to `main` with GPT review GO.
- [x] PR #35 merged to `main` on owner order before its closure check.
  The closure check subsequently returned GO.
- [x] PRs #48, #49 and #51 (Lots 0b, 6a and 4a) merged to `main` through
  `89f893a`. Lot 6a carried DeepSeek GO and a Muse Wonder full review GO;
  Lot 4a carried a Muse NO-GO on a P0 false negative until `61fce7d`
  fixed the certificate and the Muse closure returned GO.
- [x] PR #41 merged at `f4451bd`. PR #52 recorded it at `b326c37`.
- [x] PRs #53, #54 and #55 merged at `631a416`, `77f8027` and `6f21b85`.
