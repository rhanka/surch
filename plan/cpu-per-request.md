# CPU per Request Plan

- Primary track: A - perf / optimisation. Track D owns matchID parity
  and the paired VM campaign.
- Branch: `main` for merged lots, through the CPU Lot 4a merge `89f893a`;
  `lot5c-fuzzy-profile` carries the Lot 5d work in PR #41, `lot5-fuzzy`
  carries draft PR #39, and PR #50 carries draft Lot 6b.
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

### Remaining work in priority order

- [ ] Lot 5d, PR #41 on `lot5c-fuzzy-profile`: walk postings
  term-at-a-time for scored fuzzy disjunctions, following the Lot 5c
  profile below.
  - [x] Round 1 walked postings term-at-a-time and was rejected: GPT
    review returned NO-GO on a P1 memory finding.
  - [x] Round 2 shares one block directory per term and segment, and
    releases batch cursors on fallback. GPT closure GO and DeepSeek
    closure GO; CI green.
  - [x] Release harness CPU fell from 603.9 to 38.3 ms, with round 2
    inside noise.
  - [x] Partial real ABBA, 2 of 4 passes at host load 33-47: mean CPU on
    the median sample 27.3 to 20.7 ms (-24%), fuzzy-only body 424 to
    66 ms, dominant family 21.5 to 21.0 ms.
  - [ ] Merge gate: the full ABBA with host load recorded plus the
    920-case parity. Both need the bench index copied to the kiri Docker
    engine because the host moved to kiri; the copy is throttled to
    20 MB/s, runs alone under `~/.kiri/fleet.lock`, and waits for at
    least 62 GB free.
- [ ] Resolve draft PR #39: superseded by Lot 5d, close after PR #41
  merges. Lot 5 bounded top-k fuzzy walk and Lot 5b document-at-a-time
  scoring showed no gain or a regression on the real median sample; Lots
  5c and 5d replace that approach.
- [ ] Bound fuzzy matching in `function_score.functions[].filter` by
  `max_expansions`. This pre-existing path is unused by deces-backend.
- [ ] Address permissive segment merge with corrupt source segments in
  `postings.rs`. This pre-existing behavior was noted in PR #35 review.
- [ ] Lot 6b, PR #50: parked as a draft and not merged. After two fixes
  (quadratic merges, then a dense threshold silently lowered to `N/512`)
  it gains 9% on the slow fuzziness plus `rawsort` shape (91 to 83 ms)
  but regresses the traffic-weighted median family fuzziness plus prefix
  plus `rawsort` by 3% (17.9 to 18.5 ms) against Lot 6a.
- [ ] Complete the executor follow-ups in [exec-lot.md](exec-lot.md).
- [ ] Lot 6: add a block decode fast path. Lot 6a landed the verified
  per-block visitor, and draft PR #50 keeps the Lot 6b variants.
- [ ] Lot 3: skip unobservable scoring on field-sorted paths, so an
  explicit score request still scores while a sort-only request does not.
- [ ] Lot 4: add ordinal columns for `/agg` and range queries.
  - [x] Lot 4a answers restricted ranges from the certified lexical
    column, PR #51.
  - [ ] Lot 4b: ordinal top-K on the same certified column.
- [ ] Design CPU Lots 3 and 4b in the ChatGPT web lane (GPT-6.2 Extra
  High) now that Lots 6a, 4a and the parked 6b carry measurements.
- [ ] Remove the flaky time bound in `search_cost_led_tests.rs`,
  `reopened_disk_scoring_skips_dense_required_postings`.
- [ ] latf harness: read `surch_dbg_range_regime_total` so a bench run
  reports which range regime (`ordinal` or `source_verify`) serves a
  restricted shape.
- [ ] Lot 7: revisit hydration and serialization after higher-cost work.
  Together they consume less than 1% on median requests.
- [ ] Run interleaved release A/B/B/A measurements and record host load.
- [ ] Run the next paired matchID VM campaign in
  [mvp-matchid.md](mvp-matchid.md#december-performance-qualification).

## Gates

- [ ] A, same resources: achieve maximum throughput within the SLO of at
  least 2x Elasticsearch on the real workload mix.
- [ ] B, smallest qualifying envelope: achieve at most 0.5x the cost of
  Elasticsearch, using prices for both vCPU and GiB.
- [ ] Apply the shared gates to either route: p95 for each route at most
  Elasticsearch's p95, zero Elasticsearch parity gaps and zero OOMs.
  The previous 1.2x thresholds remain the A/B stop thresholds.

## Evidence

CPU per request is container cgroup CPU measured on release images with
28.9 M docs, a disk-backed layout and warm runs. The CPU lot sequence
since `9c182b0` ran at 1 CPU in alternated ABBA passes and kept 920/920
response parity against `main` on the load corpus. The
[matchID plan](mvp-matchid.md#december-performance-qualification)
records the separate cold VM comparison from run G.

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
- [x] Lot 5d partial real ABBA, 2 of 4 passes at host load 33-47: mean CPU
  on the median sample 27.3 to 20.7 ms (-24%), fuzzy-only body 424 to
  66 ms, dominant family 21.5 to 21.0 ms. This is not a merge proof on its
  own: two passes and the host load record are missing.
- [ ] Full ABBA and the 920-case parity, both waiting on the bench index
  copy to the kiri Docker engine.
- [x] Cumulative sequence since `main` `9c182b0`, release images over the
  28.9 M-document `deces` bench volume at 1 CPU, cgroup CPU per request in
  alternated ABBA passes, response parity against `main` on the load
  corpus 920/920: the 26 slow requests moved from about 80 to about 52 ms
  of CPU, and the median sample from about 19.6 to about 17 ms.

## Merge status

- [x] PRs #33, #34 and #40 merged to `main` with GPT review GO.
- [x] PR #35 merged to `main` on owner order before its closure check.
  The closure check subsequently returned GO.
- [x] PRs #48, #49 and #51 (Lots 0b, 6a and 4a) merged to `main` through
  `89f893a`. Lot 6a carried DeepSeek GO and a Muse Wonder full review GO;
  Lot 4a carried a Muse NO-GO on a P0 false negative until `61fce7d`
  fixed the certificate and the Muse closure returned GO.
- [ ] PR #50 (Lot 6b) stays a parked draft and is not merged.
- [ ] PR #41 (Lot 5d) open on `lot5c-fuzzy-profile`: GPT NO-GO on round 1
  for a memory P1, GPT closure GO and DeepSeek closure GO on round 2, CI
  green. Merge waits for the full ABBA with host load and the 920-case
  parity, so it waits on the bench index copy to the kiri Docker engine.
- [ ] PR #39 remains draft and unmerged; close it once PR #41 lands.
