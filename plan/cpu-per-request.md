# CPU per Request Plan

- Primary track: A - perf / optimisation. Track D owns matchID parity
  and the paired VM campaign.
- Branch: `main` for merged lots, `lot5c-fuzzy-profile` for the Lot 5d
  work in PR #41, and `lot5-fuzzy` for draft PR #39.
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
- [ ] Complete the executor follow-ups in [exec-lot.md](exec-lot.md).
- [ ] Lot 6: add a block decode fast path.
- [ ] Lot 3: skip unobservable scoring on field-sorted paths.
- [ ] Lot 4: add ordinal columns for `/agg` and range queries.
- [ ] Design Lots 6, 3 and 4 in the ChatGPT web lane (GPT-6.2 Extra High)
  once the Lot 5d ABBA delivers a fresh CPU breakdown.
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
28.9 M docs, a disk-backed layout and warm runs. The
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

## Merge status

- [x] PRs #33, #34 and #40 merged to `main` with GPT review GO.
- [x] PR #35 merged to `main` on owner order before its closure check.
  The closure check subsequently returned GO.
- [ ] PR #41 (Lot 5d) open on `lot5c-fuzzy-profile`: GPT NO-GO on round 1
  for a memory P1, GPT closure GO and DeepSeek closure GO on round 2, CI
  green. Merge waits for the full ABBA with host load and the 920-case
  parity, so it waits on the bench index copy to the kiri Docker engine.
- [ ] PR #39 remains draft and unmerged; close it once PR #41 lands.
