# MVP — Surch replaces Elasticsearch in matchID

## Finality

Serve the matchID `deces` index (~29.3 M INSEE death records, monthly
reload) from Surch instead of Elasticsearch 8.6, with deces-backend unchanged
(same `@elastic` client, same request bodies), on a node half the memory of
the current reference node.

**2026-12-18 — NO-GO for cutover.** The [finalisation plan](finalisation.md)
owns current delivery gates. The original envelope and L0–L7 history below
retain the evidence behind them. Run L cleared the measured P1 saturation
and `_msearch` CPU thresholds. The owner replay, full-scale recovery and
release qualification remain open.

## Primary track

Track D — matchID. Lots L1 and L3 report on Track A / B, L4 on Track C.

## Branch and ownership

- Branch: `main` (short-lived feature branches per lot when work runs in
  parallel; worktrees removed right after merge).
- Conductor: surch session. Counterpart: matchid session (integration study,
  double run, all matchID clusters). Surch never touches matchID clusters.
- L1: #3 SearchEngine (`crates/surch-search`, `crates/surch-api/src/search.rs`,
  `crates/surch-index` term dictionary access).
- L2: #3 SearchEngine + #4 APIServer (aggs, client compat), fixtures under
  `tests/matchid_compat/`.
- L3: Track B harness (`deploy/bench-local/`).
- L4: #4 APIServer (`crates/surch-api/src/snapshot_es/`, `aliases.rs`).

## Exit criteria (agreed with matchid 2026-11-15)

The original target was a 2 vCPU / 7–8 GB node, leaving about 4.5 GiB
including page cache and one CPU core for Surch.

- [x] Local cap proof on the available 28,917,511 documents at 4.5 GiB
  and 1 CPU after `aff1f25`. The original 29.3 M figure was a target.
  Run 1 (2026-12-05, Scaleway, 28.9 M) failed before the fix (OOM at
  21.99 M, 4 runs); the July image `b795b10` holds it (15 455 docs/s, peak anon
  3.51 GiB). Memory regression since 2026-07-06, see
  `docs/ops/surch-ci-campaign.md` "Results — run 1".
  - [x] Bisect the memory regression (local, `deces-1.36M`, 1 core, July
    mapping and build budgets; anon after indexing: good ~140 MiB, bad ~255
    MiB, clean split). First bad commit `779826b` (2026-11-15, "[L2] analyse
    every field with its declared ES chain"); last good `1981649`. Gauges
    1981649 -> 779826b: jemalloc allocated +100 MiB, index-accounted only
    +29 MiB (prefix postings 0 -> 30 MiB: `index_prefixes` now honoured), so
    ~70 MiB of allocations escape the index accounting.
  - [x] Heap-profile 779826b vs 1981649, then bring anon at 1.36 M back to
    ~150 MiB (<= 3.5 GiB at 28.9 M) keeping the ES-faithful analysis
    (deces_v2 17/17, L7 parity test, full suite).
    Cause: the `index_prefixes` side postings (DATE_NAISSANCE / DATE_DECES,
    4..6 chars, 6 entries per document) were a `BTreeSet<u32>` per prefix,
    ~12-15 bytes per id while the accounting counted 4: the "unaccounted"
    ~70 MiB was there (measured without `index_prefixes`: anon 147 MiB).
    Fix `aff1f25`: `RoaringDocSet` (insert/iter added, sealed chunks shrunk).
    deces 1.36 M: jemalloc allocated 267 -> 178 MiB, anon 262 -> 218 MiB
    (residual: ~60 MiB allocator fragmentation, active - allocated).
    Local exit-criterion run, 28 917 511 docs, MemoryMax 4608M, no swap,
    CPUQuota 100 %, July budgets, production MALLOC_CONF: PASS, 0 OOM kill,
    0 failed bulk, 2 210 s (13 084 docs/s), anon max 3 643 MiB (30 s
    samples), anon end 3 255 MiB, disk 6 949 MiB; end gauges jemalloc
    allocated 3 474 MiB, active 3 675 MiB, prefix postings 228 MiB.
    Workspace tests 1 129/1 129, fmt and clippy clean.
  - [x] Supersede the frozen `27f8adc` proposal with paired campaigns
    through L. Production ingest and query load now have measurements.
    C3 still requires a timed full-scale S3 recovery.
  - [x] Bulk request overhead (found 2026-12-05 for the global campaign):
    matchID production dataprep sends `ES_THREADS=30`, `ES_CHUNK=500`. Surch
    `27f8adc`, 1.36 M deces docs, 1 core, cap 4608M, curl called directly
    (a first measure spawning sh + curl per request at load 40+ was too low):
    1 x 10 000-doc bulks 14 106 docs/s, 1 x 500 7 397, 30 x 500 7 932 (no
    loss, exact `_count` before any refresh, 0 OOM). About 27 ms of server CPU
    per `_bulk` request on top of the per-document cost; not jemalloc decay
    (8 197), not source compression (8 565 without), not disk postings (8 023
    without); does not grow with the index. strace, 200 x 500 docs: ~830
    `madvise`, 158 `pread64`, 29 `pwrite64` per request (no perf: paranoid 4).
    At 28.9 M the projected time was ~60 min instead of ~37. The cause
    was that `maybe_flush_by_budget`
    called `PostingsBuilder::memory_bytes()` after every request, a full walk
    of the active segment (22.5 ms per request on average, 0 -> 38 ms as it
    fills to the 256 MiB budget). Fix `074fb0d`: the estimate is kept up to
    date in `add()` (unit test: equal to the full walk after every insert, so
    flushes trigger at the same point). Conductor re-measure, 1.36 M: 30 x 500
    7 932 -> 15 126 docs/s, 1 x 10 000 14 106 -> 15 655 docs/s, 0 loss, peak
    1.06-1.2 GiB. Tests 1 140/1 140; es-oracle 47587367354 unchanged (17/17,
    16/16, 30/30, 28/30 ES NPE). Not in the campaign image (27f8adc frozen).
- [x] `deces_v2` query corpus passes the parity gate against ES 8.6.1
  (es-oracle 46526650529, 10 k enriched slice). D1 strengthened the
  oracle. D3 covers acceptance on the frozen release.
- [x] Measure p95 and link rows/s under equal caps in campaign v1
  (L3 below). The current release SLO remains open under E1.
- [ ] Measure full-scale S3 artefact size and restore time under C3.
- [x] VM request for criteria 1, 3 and 4 drafted (OVH GRA11 b3-8 + d2-8,
  phase `surch-ci`): `docs/ops/surch-ci-campaign.md`.
- [x] VM request sent to matchID on 2026-12-01.
- [x] Campaign wrapper `deploy/bench-local/vm-surch-ci.sh` over `fair-ab.sh`
  (load corpus + driver: `scripts/matchid/gen-deces-backend-load.ts`,
  `scripts/bench/deces-backend-load.ts`).

Owner decisions relayed by matchid (2026-11-16):

- Parity is judged on deces-backend outputs, not on raw engine responses:
  same hit selection under `min_score: 5`, same top-k order, same totals,
  and every score that reaches the backend output (`maxScoreES` raw,
  `scores.es` rounded in steps, score.ts). `maxScoreES` raw keeps the
  exact-parity bar unless the owner masks it (matchID decision D18). L7
  therefore still targets bit-exact `_score` / `max_score`.
- Bench targets both OVH b3-8 (2 vCPU / 8 GB) and d2-8 (4 shared vCPU /
  8 GB); the OVH migration waits on that result.
- The Node backend is inside the envelope: "half the memory and load"
  applies to the whole matchID stack, not only the engine.
- GEOPOINT_NAISSANCE / GEOPOINT_DECES are WKT strings `POINT (lon lat)`
  (dataprep `geopoint_2d`); Surch must index, query and return them
  verbatim.

## December performance qualification

The 2026-12-13 owner target and A/B stop thresholds are recorded in the
[CPU plan](cpu-per-request.md#gates). The comparison uses the real mix
and requires p95 per route at or below Elasticsearch, zero parity gaps
and zero OOMs. The 920/920 guardrail measures non-regression against a
frozen Surch reference. The local bench volume was deleted on 2026-12-18
at the disk threshold. Parity gates now rely on `es-oracle` and the
matchID VM.

- [x] Run G on the matchID VM used a cold pass at 28.9 M docs with equal
  envelopes for both engines. Traffic-weighted Surch/Elasticsearch CPU
  was 0.60 at 2.5 CPU / 8 GiB and 0.54 at 2 CPU / 4 GiB. Surch disk reads
  were about a quarter
  of Elasticsearch's, and Surch had zero OOMs at 2 CPU / 2 GiB. One
  fuzzy-only body took 1.88 s on Surch versus 0.41 s on Elasticsearch and
  shifted the weighted ratio from about 0.31 to about 0.60. Warm passes
  were invalid because the harness left the response cache enabled.
- [x] PR #40 (`e90f0b9`) corrected an Elasticsearch parity gap in nested
  `minimum_should_match` source verification. An unbounded fuzzy match
  had re-admitted a document (Elasticsearch 0 hits, Surch 1). The fix
  honors `max_expansions` and counts each direct `should` once. The
  920-case Surch reference replay was unchanged.
- [x] PR #38 (`a7c9e56`) delivered bounded parallel `_msearch` with
  item-level 429, global admission 429 and queue-inclusive `took`.
  The [execution plan](exec-lot.md) records the remaining open-load work.
- [x] Run H (`f4451bd`) reached 2.38× P1 throughput and 1.36×
  `_msearch` efficiency. Run I (`5e240ce`, ES7 write changes) ingested
  15,325 vs ES 13,239 docs/s without OOMs. Tie-equivalent parity
  was 291/292, with a boundary tie still unverified.
- [x] Runs J and K both reached 292/292 tie-equivalent parity vs ES.
  Strict order remains diagnostic. A page boundary requires proof of a tie.

  | VM run | SHA | P1 throughput vs ES | Warm CPU Surch/ES P1 / P2 | `_msearch` rows/CPU-s vs ES |
  |---|---|---:|---:|---:|
  | J | `89f893a` | 3.04× | 0.38 / 0.20 | 1.89× |
  | K | `77f8027` | 2.92× | 0.39 / 0.21 | 1.87× |
  | L | `6f21b85` | 3.12× | 0.34 / 0.17 | **2.22×** |

  K ingested 14,183 vs ES 13,442 docs/s, peak 4.83 GB, exact count
  28,917,511 and zero item errors. Totals and scores matched. P1 was
  closed loop (114.4 vs 39.1 req/s). Six serial `_msearch` batches used
  14.67 vs ES 27.50 CPU seconds. K needed about 6.3% less Surch CPU for
  the same matched rows. **FAIL against 2×**.
- [x] Run L (`6f21b85`, Lot 7) reached 21.0 matched rows per CPU-second
  on `_msearch` vs ES 9.5, **2.22×, PASS against 2×**. From K to L,
  Surch CPU fell from 14.67 to 12.51 s while ES stayed close to its
  baseline (27.50 to 27.75 s). P1 saturation reached 122.9 vs ES 39.4
  req/s. Surch ingested 14,198 docs/s with zero OOMs across the run.
  Tie-equivalent parity was 292/292 (`equal` 179, `order_tie` 69,
  `set_diff` 44, `total_diff` 0). The [local ABBA](cpu-per-request.md#evidence)
  measured nested MSM separately.

### Owner replay

- [x] Freeze the `linux/amd64` candidate at A3 (`30c85e8`) and send
  the image reference to matchID. The digest excludes A3b (`1c965ad`).
  Its write changes are outside the read-only replay.

  `ghcr.io/rhanka/surch:sha-30c85e8fe99483f1e5d67a8ea28703b84826fecf@sha256:17a166264571d839468fa0dd78e08ee2895d79ca57049185bc3f448c411dd63f`

- [ ] D3 awaits matchID PR #155 and the capture of one production hour.
  Replay the same read-only workload on the frozen image and the
  `6f21b85` baseline. Run one real CSV matching job (bulk `_msearch`)
  alongside individual searches, scrolls and counts. Assess the
  [owner’s two paths](cpu-per-request.md#gates) against ES and report
  accepted CSV rows separately from nonempty pages.
- [ ] Replay bulk CSV `_msearch` with 50 items per envelope and three
  envelopes in flight.
- [ ] Set `request_cache=false`, capture `io.stat` on the cold pass and
  include the 2 CPU / 2 GiB tier. Publish per-route p95, parity and OOM
  results against Elasticsearch for the shared gates.

A4 depends on per-route p95 from this replay. The PR #31 composite-page
comparison (3.9 s vs ES 1.96 s) is historical. Later local shared-walk
tests (`236ff45`, merged in `d67d919`) reduced warm p95 from 1,474 to
730 ms for `agg_last` and from 976 to 512 ms for `agg_q`. These timings
cover different aggregation workloads and leave the production gap open.

## Interface decision

- [x] matchID accepted the ES-compatible subset used by deces-backend
  without an adapter. The contract uses a frozen `deces_v2` corpus from
  `packages/deces-backend/src/buildRequest.ts` with synthetic inputs (no
  production queries, no user CSV).

## Baseline (state on 2026-11-15, `main` 37314e6)

- Parity: B1 oracle 30/30, 0 divergence vs ES 8.6.1 (`ci-k8s` 26192816780),
  1 000-doc corpus only.
- Memory at 28.9 M (2026-07-13, 8 engine CPUs): anon steady state 2 751 MB
  vs ES 3 835 MB. The later one-core measurement appears above.
- Disk at 28.9 M (2026-07-13): 12 296 MiB vs ES 9 115 MiB, before D1 (block
  `_source`, -67 % `_source` at 1.36 M) and D2 (postings bit-packing).
- Build: ~12 k doc/s at 28.9 M.
- Superseded by L1/L1c and L4. This baseline lacked indexed candidate
  selection for key query families and restore renaming. Surch still
  requires a build from the same source NDJSON as ES.

## Lots

- [x] L0 — Refresh conductor plans: this file + `PLAN.md` MVP section.
- [x] L1 — Fuzzy and non-term clauses served from the index
  (`e992631` and `73e5247`).
  - [x] Fuzzy term expansion over the per-field FST term dictionary with a
    custom Damerau-Levenshtein `fst::Automaton` (the `fst` levenshtein
    feature has no transpositions); wire the unused
    `surch_search::expand_fuzzy_terms` semantics (`prefix_length`,
    `max_expansions`). Fuzzy is ON by default in deces-backend
    (`requestInput.ts`), so this covers default UI search, `q`, `/agg`,
    CSV export scroll pages and link rows.
    Branch `worktree-agent-af16e91d23b04f656`: `b4ebe9a` (automaton
    `surch_index::fuzzy`, `TermDictionary::fuzzy_terms`,
    `DocumentIndex::fuzzy_terms` over every segment, Lucene top-terms
    selection in `surch_search::fuzzy`), `c79231f` (property tests vs
    `bounded_damerau_levenshtein`, single / multi-segment / disk-backed FST
    walk).
  - [x] Postings-backed candidates for `match`+`fuzziness` and `fuzzy`
    (`e53df7f` state accessors, `b746f0f` search wiring + exact candidate
    set + BM25 over expansions, `632c9fd` oracle parity tests on RAM /
    multi-segment / disk layouts).
  - [x] Candidate push-down through root `function_score` (inner query),
    including with aggregations / custom sort / `min_score`; candidate
    resolution returns `(ids, exact)` decided during resolution (`81473ed`,
    branch `worktree-agent-a38723b4f2ef11543`).
  - [x] `range` on text / keyword / numeric fields from the term
    dictionary (FST byte range or numeric term walk, every segment, RAM and
    disk-backed; `range_field_matches` applies the same per-type ES plan, so
    the set is exact) and `geo_distance` / `geo_bounding_box` /
    `geo_polygon` from the `geo_point` term dictionary (one term per
    distinct point); both resolve last inside a `bool`, restricted to the
    sibling intersection, and next to <= 2 048 sibling candidates they are
    checked on those documents' `_source` (`48bc647`, `81473ed`,
    `7bfb33a`). `match_all`-equivalent wrappers served as `match_all`.
  - [x] Guard: no full-scan path reachable from any `deces_v2` shape
    (counter + test).
    - [x] Counter `surch_dbg_full_scan_fallback_total{query_type}` on every
      `_source` full-scan fallback of `match_documents_for_index`, and a
      test proving fuzzy / bool-of-fuzzy shapes never reach it (`a480f2a`).
    - [x] Extend the test to every `deces_v2` shape: module
      `l1b_build_request_guard_tests` (`crates/surch-api/src/search_l1b_guard_tests.rs`)
      ports `buildRequest.ts` / `queries.ts` and emits 47 shapes (simple
      `q`, `id` via `_msearch`, advanced fuzzy / exact, date prefix / range /
      limits, age, geo, link blocks via `_msearch`, `/agg` terms /
      date_histogram / composite + cardinality / `after`, no-criteria
      `/agg`); RAM, multi-segment and disk-backed: 0 fallbacks and match
      set equal to brute force (`81473ed`, `7bfb33a`).
  - [x] Pre-existing bug fixed on the way: keyword `prefix` matched nothing
    on a disk-backed layout (`48bc647`).
  - [x] High-df fuzzy OR scoring cost (`q` "jean pierre": 42 501 hits of
    200 k, 43.7 ms; ~21 % of 29 M would be scored). MaxScore / top-k
    pruning does not apply to the deces `q` and advanced shapes
    (`track_total_hits: true` + `min_score` require scoring every match,
    in ES too); merged fuzzy pass delivered by L1c below (`39bdebc`).
  - L1b 200 k synthetic release measurement
    (`tests/l1b_measure.rs`, local, median of 5, before = `1422bd1`):
    birth range alone 968 -> 0.87 ms; age range alone 926 -> 0.81 ms;
    death > 2000 + sex 513 -> 11.3 ms; geo 5 km alone 896 -> 1.3 ms;
    name + geo 25.2 -> 4.1-4.4 ms; name + birth range 20.0 -> 4.3-5.0 ms;
    link name + birth range 56.9 -> 4.4-4.8 ms; `q` stop words only
    (`match_all`, `min_score` 5) 864 ms -> 7 us; unchanged: name-only
    shapes (21-31 ms both, noise), link name + full date (4.6-5.2 ms),
    `/agg` without criteria 950-990 ms (whole-index `_source`
    aggregation, lot L2 item "avoid whole-index materialisation").
  - [x] Unit, replay and smoke evidence (see also L1c).
    - [x] Unit/parity tests (fuzzy part): `matchid_compat` and existing
      fuzzy tests green; 200 k synthetic measurement
      (`fuzzy_postings::measure_candidates_vs_full_scan_on_200k_docs`,
      release, local, 5 runs): `match nom dupont` AUTO 3 615 candidates
      (1.8 %) median 8.7 ms; `bool must[fuzzy nom, fuzzy prenoms] +
      filter` 145 candidates median 3.3 ms; `match prenoms "jean pierre"`
      AUTO OR 30 802 candidates (15.4 %) median 139.8 ms (scoring cost
      O(candidates x expanded terms), follow-up); full-scan baseline
      (`wildcard`) median 151.8 ms.
    - [x] B1 passed 30/30 on the GitHub runner (run `47535237651`).
      The former `ci-k8s` request is superseded.
  - ES fuzzy deviations accepted (L1): scoring over the expanded terms with
    Lucene's per-term similarity boost and blended (max) doc freq per token
    follows ES's `top_terms_blended_freqs_N`; since L7 the kernel is ES 8.6.1
    `LegacyBM25Similarity` in f32, verified on the L7 corpus. PR #40
    bounded fuzzy source verification. D2 (#59, `b186880`) also bounded
    fuzzy matching in `function_score` filters.
  - ES range / geo deviations accepted (L1b): a non-numeric bound on a
    numeric field matches nothing (ES: HTTP 400); `float`/`double` compare
    as f64 (ES: field precision); `gt`+`gte` both given intersect (ES: the
    last one wins; Surch behaviour unchanged); a numeric bound on a
    text/keyword field is compared as its decimal text (Java `toString` for
    integers, Rust shortest repr otherwise); `range` on a `date` field has
    no term walk (counted full scan unless <= 2 048 sibling candidates; not
    emitted by `buildRequest.ts`); a `geo_point` indexed as a `[lon, lat]`
    array declines to the counted full scan (the indexer flattens it).
    `range_field_matches` now follows the term-level ES semantics on
    `_source` too (analysed tokens for text, normalised bound for keyword,
    numeric order for numbers, multi-valued); geo `_source` checks accept
    arrays of points.
- [x] L1c — Indexed aggregations and merged fuzzy scoring landed in
  `7336fde`. Full-scale measurements follow in L3.
  - [x] Index-time JSON value kinds per top-level scalar field (one
    non-blank term equal to the read value, or an integer `|n| <= 2^53`
    indexed as its decimal text), recomputed by a full rebuild, OR-ed by
    appends; `META` format 3 (format 2 still opens, kinds unknown);
    `IndexReader` doc-values accessors (`edeafe1`).
  - [x] `size: 0` aggregations (terms, date_histogram, cardinality,
    composite incl. `after`) served from sub-field columns (`.raw`) or term
    dictionary x postings over the matched ids, never `_source`; same
    finishing code as the `_source` path. Declines: field not provably
    rebuildable, superset candidates, index missing live documents,
    <= 2 048 matches (`39bdebc`).
  - [x] Whole-index `/agg` counts from term document frequencies (term
    metadata only); a declined candidate set is reused by the general path;
    `min_score <= 0` skips per-document scoring (`d8a8642`).
  - [x] Merged fuzzy scoring pass: each fuzzy clause occurrence scored for
    the whole candidate batch in one walk of its expanded postings,
    bit-identical (`39bdebc`).
  - [x] `bool.should` with `minimum_should_match: 1` resolves to the exact
    union (deces `nameQuery`, two-name `q`): no `_source` re-check
    (`39bdebc`).
  - [x] Tests: doc values vs brute force on RAM / multi-segment /
    disk-backed / disk multi-segment layouts with deletes, composite paging
    to exhaustion, declining fields, restart from the data directory;
    merged fuzzy pass vs per-document scorer (f32 bits + full responses)
    (`search_l1c_tests.rs`, `39bdebc`, `d8a8642`).
  - [x] Measurement `tests/l1c_measure.rs` (`bbd9618`), release, local,
    median of 5, real `deces_index.yml` analysis, prod env (disk postings,
    block `_source`, 256 MiB flush budget), 4.5 GiB cgroup cap. Response
    digests identical before/after on every shape. 200 k (before -> after):
    `/agg` terms no criteria 1 186 -> 1.6 ms; terms `NOM.raw` 1 130 -> 1.8 ms;
    date_histogram 1 134 -> 9.5 ms; composite sex x dept 1 565 -> 3.2 ms;
    composite page 2 1 213 -> 3.3 ms; composite city x date page 2
    1 328 -> 42 ms; composite with fuzzy prenoms criteria 168 -> 4.2 ms;
    `q` two names 25.9 -> 3.9 ms; advanced fuzzy prenoms 4.9 -> 1.7 ms;
    RSS peak 1 367 -> 710 MiB. 1.36 M (before -> after): `/agg` terms no
    criteria did not finish its first shape in 13 min (RSS 4.2 GiB at the
    cap, reclaim thrash) -> 11.6 ms; date_histogram -> 52 ms; composite
    -> 23 ms; city x date page 2 -> 211 ms; composite with fuzzy criteria
    1 206 -> 38 ms; `/agg` name criteria 209 -> 47 ms; `q` two names
    214 -> 33 ms; fuzzy prenoms 62 -> 9 ms; RSS steady 1.23 GiB. Builtin
    tokenizing analysis (L1 shape, 291 k fuzzy matches of 1.36 M): fuzzy
    prenoms 216 -> 62-75 ms, `q` two names 415 -> 92-130 ms, `q` jean
    pierre 74-113 -> 85-119 ms (no gain, within the run-to-run noise).
  - [x] Replace linear estimates with the L3 measurements. PRs #30,
    #31, #32 and #33 addressed keyword sorts, composite pages, matched
    sets and the empty function-score aggregation with hits.
  - [x] `19b4923` fixed blank terms aborting the rest of an indexed batch.
- [ ] L2 — `deces_v2` contract.
  - [x] DSL gap map deces-backend ↔ Surch with file:line evidence
    (matchID main `6732755`, Surch `37314e6`; kept outside the repo at
    `~/.cache-tmp/h2a-lanes/surch-cond/dsl-gap-map.md`, to be promoted under
    `docs/wp-d-matchid/` with the contract). `missing` agg and nested
    sub-aggs are NOT used by deces-backend: dropped.
  - [x] Composite agg emits `after_key` on every non-empty page
    (deces-backend `/agg` looped forever otherwise): `ea2cd47`.
  - [x] Empty `bool` (`bool{}`, `bool{should:[]}`) behaves as `match_all`
    instead of HTTP 400 (`ea2cd47`) (breaks `/agg` without criteria and `_msearch` link
    chunks).
  - [x] `GET /_cat/indices/{index}?h=creation.date.string` + stored creation
    date (`/version` endpoint): `index.creation_date` in the persisted
    settings, `strict_date_time` UTC print, `h` / `v` / `format`, patterns
    and aliases, text table for the restore-job forms (`0e101c0`).
  - [ ] L2b — Extend differential coverage of the merged response shapes
    (`0e101c0`, `docs/wp-d-matchid/l2b-response-shapes.md`).
    - [x] Key order of search / hit / msearch / scroll / count / aggs
      (workspace serde_json `preserve_order`, ordered envelope structs),
      `_source` in document key order, `sort` values on field sorts,
      `_score` always written, `max_score` null on field sort / `size: 0`
      (`72a32e6`).
    - [x] Root `match_all` / no query score the boost 1.0 and honour
      `min_score` (`72a32e6`).
    - [x] Aggregations in request order; terms `doc_count_error_upper_bound`
      + `sum_other_doc_count`; composite `after_key` first, numeric keys
      sorted by value; keyword keys normalised (`72a32e6`).
    - [x] Golden byte tests `tests/es_response_shapes.rs` (11/12
      es-source-derived) + walk-vs-general-path guard on 3 layouts
      (`72a32e6`).
    - [x] `match_phrase`: not emitted by deces-backend (grep matchID
      `6732755`), positions left out of scope.
    - [ ] ES 8.6.1 differential run of the golden families (bytes,
      `took` / `_scroll_id` masked).
    - [ ] Verify residual `_cat` placeholders and sorting against ES.
      Exact cardinality above 3,000 is accepted. `3a5b754` addressed
      root term scoring and `0d85aa5` covers the error corpus.
    - [x] ES errors on the oracle corpus (es-oracle pass 2, real mapping):
      sort on a `text` field = ES 400 `search_phase_execution_exception`
      (fielddata disabled): ES envelope with `root_cause` /
      `failed_shards` / `caused_by`, `_search` + `_msearch`,
      `fielddata: true` refused, oracle normalises the node id (from
      `wip/es-text-sort-400` `9c4d946`, body checked on es-oracle run
      46498178536). Not used by deces-backend (its sorts hit `.raw` / NORM
      fields). Merged to `main`: `0066458` + `bb9a812` (1124 tests green).
      es-oracle 46531600789 (`bb9a812`): real-mapping pass 28/30 identical,
      the two text sorts now byte-identical to ES (node id masked); the
      last divergence is the ES NPE below. deces_v2 still 17/17.
    - [x] ES error responses identical to ES 8.6.1 (branch `es-errors`,
      es-oracle pass 6 `replays/errors.json`, 37 requests incl. valid
      counter-examples, blocking; 37/37 on run 47930390204; six
      ChatGPT 6.2 xhigh reviews, GO on the sixth).
      - [x] Pass 6 added (14 error requests), first run 47880413296: 16
        divergences on 14 requests.
      - [x] `index_not_found_exception` envelope (17 call sites): `bb31238`.
      - [x] Result window shard failure, negative `from` / `size`, sort
        order, `min_score` string, `fuzziness` text: `93766ea`.
      - [x] Unparsable scroll id 400 (base64 / `readString` cause) and
        unparsable `date` range bound 400 (fixed-width declared formats
        only, never a false 400): `f5acbba`, es-oracle 47889698338.
      - [x] Located errors (`line` / `col` from the raw body): unknown
        top-level key, scalar `bool` clause: `d4e5ed6`.
      - [x] Oracle sends the replay's own method (GET was sent as POST);
        index API with an empty body = ES `request body is required`.
      - [x] `unknown query [x] did you mean any of [...]?`: ES 8.6.1
        query registry (SearchModule + default-distribution modules and
        x-pack plugins, deprecated names, v7 names excluded) and
        `SuggestingErrorOnUnknown` (Lucene Levenshtein > 0.5), located,
        caused by `named_object_not_found_exception`. Queries ES knows
        but Surch does not serve keep Surch's `unsupported` refusal.
      - [x] Pass 6 blocking (0 divergence expected).
      - [x] Review 1 (NO-GO) and review 2 (NO-GO limited to dates)
        addressed: valid-request counter-examples in the oracle (results
        compared, not only statuses), multi-index target never refused,
        Jackson byte columns and CR / LF / CRLF, `from` message,
        `min_score` as `f32`, fuzziness cause.
      - [x] Numeric `date` range bounds as ES 8.6.1 `dateRangeQuery`:
        a number without a query `format` forces `epoch_millis` on both
        bounds, Java text of the number (`Double.toString` for a
        fraction), `epoch_millis` grammar, round-up on `gt` / `lte`,
        millisecond interval: `c5e8192`, `958aa43`, es-oracle 47913096424.
      - [x] Reviews 3-5 (dates) addressed: `epoch_millis` second parser
        (trailing `.`), `cannot parse empty date`, last of `gt` / `gte`
        wins, `Long` bounds, JDK `Double.toString` two digits, ES rewrite
        short-circuits before validation (field without indexed values,
        `gt` reaching `Long.MAX_VALUE`, date math under any format):
        `c9e192c`, `eaf59fc`, `3d123de`, `394e89e`.
      - [x] Review 6: GO (no P0); P2 applied (assert 200, not "not 400").
        Merged to main.
      - Known open points (not blocking matchID): priority between
        simultaneous errors, UTF-8 BOM, `fuzziness: "1F"`, causes with
        several declared formats, query `time_zone` ignored, both `gt`
        and `gte` given (ES keeps the last read), a query `format` not
        applied to evaluation, date mapping without a declared format
        (Surch default `yyyyMMdd`), nominal overhead not measured,
        conservative validation (some ES 400s still answered 200), field
        without values not replayable in the oracle (integration test only).
    - [x] Prerequisite (`bb9a812`): ES 8.6.1 dynamic string mapping
      (`text` + `.keyword`, `ignore_above: 256`; numeric strings no
      longer `keyword`) and `ignore_above` on `keyword` fields (parse,
      `GET _mapping`, postings, field statistics, sort, aggregations;
      UTF-16 length), `META` format 4 (formats 2 and 3 still open). The
      tests sorting dynamic strings now sort on `<field>.keyword`;
      expectations are es-source-derived (`DynamicFieldsBuilder`,
      `KeywordFieldMapper`, tag v8.6.1).
    - [x] ES 8.6.1 differential run of the dynamic string mapping and
      `ignore_above` cases: es-oracle pass 4 (non-blocking), empty mapping,
      `tests/matchid_compat/dynamic/slice-dynamic.ndjson.gz` (slice-1000
      subset + 6 LONG_NOTE edge cases incl. UTF-16 length),
      `replays/dynamic_strings.json` (16 requests, `--strict-hits`). First run
      46537078858: 12/16 identical (`.keyword` sorts and terms, text-sort
      400, ignore_above 256 / 257 / UTF-16 boundary, ranges); ES maps the
      dynamic number as `long` (Surch `integer`, no query impact). Fixed
      after it: `exists` on a multi-field sub-field (was always false,
      ignore_above now respected) and root `term` BM25-scored like ES
      (3.5867815 / 0.9808291 reproduced bit for bit). The remaining
      score difference involved the field holding 129 emojis.
      Confirmed by the BM25 statistics: ES counts 6 documents and 140 terms
      on LONG_NOTE, Surch 5 and 11 (1.2067741 vs 2.3938298 reproduced).
      es-oracle 47535237651 (28af553): dynamic 16/16, deces_backend 17/17,
      B1 30/30, real mapping 28/30 (ES NPE, unchanged).
    - [x] `standard` tokenizer `<EMOJI>` tokens as Lucene 9.4.2
      `StandardTokenizerImpl.jflex` (Unicode 12.1 `Emoji`,
      `Extended_Pictographic`, modifier, ZWJ, keycap, flag and tag
      sequences). Not hit by deces (Latin text). `emoji.rs`: a UAX#29
      segment without letter or digit is one token when it starts with an
      Extended_Pictographic character (copyright, trademark, arrows
      included, as `EmojiChar` in the jflex), an emoji modifier, a flag pair
      or a `#` / `*` keycap. Left: U+FE0E stays in the token; Unicode 16.0.
      Independent code review 2026-12-05 (Hydrogen, review of aff1f25 and the
      emoji commits), fixes built by Neon: `81af078` (allocation-free
      `RoaringDocSet::iter`, `from_sorted` on reload), `1344dd8` (ZWJ split
      from word tokens, `max_token_length` on emoji tokens, flags with
      Extend in between). es-oracle 47551251836: unchanged 17/17, 16/16.
    - [x] `oracle_runner` bootstrap replay compares `took` (0 expected):
      fails under machine load (8 ms at load 45). Ignore `took` there.
      Fixed in the manifest (`comparison.ignored_paths`, same as the other
      replays), tests 1 143/1 143.
    - [ ] Residual deviations of the dynamic mapping (doc §"Deviations
      kept"): no `date_detection` (a date-shaped string is `text` +
      `.keyword`, ES maps `date`), no `_ignored` hit metadata,
      aggregations on `text` not refused, one value per document for a
      multi-valued string under a stored sub-field projection.
    - [x] `prefix` of 3 chars on `DATE_NAISSANCE` (text + `index_prefixes`):
      ES 8.6.1 answers HTTP 500 `null_pointer_exception` (ES defect in
      `MultiTermQuery.rewriteMethod`); Surch answers the hits. Not
      reproduced on purpose; deces-backend sends 4 chars, where both agree.
    - [x] matchID API replay at 10 k (ES 8.6.1 vs surch, matchID
      `tmp/studies/es-to-rust/exec-fix-report.md`): 42/45. A (`/agg`
      cardinality exact 7751 vs ES HLL++ 7787): owner accepts the exact value
      (documented exception, 2026-12-03). B (`GET /_alias/{name}` missing):
      ES `RestGetAliasesAction` writes `error` as a string then `status`;
      surch now does the same on `/_alias/{name}` and `/{index}/_alias/{name}`.
      C (`terms` on the `text` field `NOM`): the fielddata 400 now covers
      aggregations (`terms`, `date_histogram`, `cardinality`, `composite`
      sources) as well as sorts; 12 tests moved to `.keyword` / a `date`
      mapping. 1128 tests green.
    - [x] `_msearch` 3x slower than ES on a workstation (matchID replay, single
      measure): the searches ran one after the other on an async worker.
      Now on a blocking thread, spread over the rayon pool (size follows
      the cgroup quota and affinity, order kept). 200 k, deces-backend load,
      link chunk of 50 rows, 2 alternated runs: uncapped (32 CPUs) 216 / 219
      -> 2419 / 2487 rows/s; 1 core 216 / 218 -> 199 / 215 (neutral within
      noise), search p95 unchanged. A/B 26e5b27 vs 8cd9959 at 1 core:
      215 / 216 vs 217 / 217 rows/s, no regression since L7 (the lower
      absolute rate than on 2026-11-30 is host load).
  - [ ] Analysis parity: `pattern_replace` char_filter (`alphanum`),
    configurable normalizer chain, real `deces_index.yml` mapping
    (DATE_* are `text` + `index_prefixes{4,6}`, `PRENOMS_NOM`, `PRENOM_NOM`,
    edge_ngram `max_gram` 10). Analysis implementation merged in `5dafef3`.
    - [x] Found by the L1b guard: Surch's default `text` analyzer is
      `simple` (drops digits) where ES uses `standard`, so DATE_* without
      an explicit analyzer index no term; and a `match` on a keyword
      sub-field (`DATE_NAISSANCE.raw`, `COMMUNE_NAISSANCE.raw`) analyses
      the query with that same `simple` default (`IndexMapping::analyzer`
      only looks up top-level fields): digits dropped, hyphens split, so
      `match DATE_NAISSANCE.raw "19290107"` and `match
      COMMUNE_NAISSANCE.raw "Saint-Etienne"` match nothing (exact-mode
      advanced search and the `.raw` boost of `fuzzyShouldTermQuery`).
      Fixed: default `text` analyzer = ES `standard` (UAX#29, Java
      lowercase, `max_token_length` 255) `95a9e0b`; every field and
      sub-field indexed and queried through its declared chain, keyword
      `match`/`term` through the normalizer `5e1e9b7`.
    - [x] `pattern_replace` char filter (Java regex translated to the
      `regex` crate, Lucene offset correction) and configurable
      `char_filter -> tokenizer -> filter` chains for analyzers and
      normalizers, compiled from `settings.analysis`; unsupported
      referenced components fail index creation `95a9e0b`, `5e1e9b7`.
    - [x] Real mapping fixture `tests/matchid_compat/deces/mapping_real.json`
      (matchID `6732755`, conversion rules in the deces README) `5e1e9b7`,
      `e184d0d`.
    - [x] `_analyze` parity table `analyze_parity.json` (53 rows: 1 es-doc,
      49 spec-derived, 2 es-unverified, 1 known-deviation; Surch matches
      all) `e184d0d`.
    - [x] L1b guard on the real mapping (`PUT /deces` with the fixture):
      47 shapes x 3 layouts, 0 full-scan fallbacks, match sets equal to
      brute force, L2 empty-set exception removed `5e1e9b7`, `013e73b`.
    - [x] Persistence: `META` format version 2 (custom normalizer name,
      analysis stored as declared JSON); version-1 data directories fail
      closed and must be re-indexed `5e1e9b7`.
    - [ ] ES 8.6.1 oracle replay of `analyze_parity.json` (no row run
      against ES yet).
    - [ ] Verify declared analysis after a snapshot v2 restore in C3.
  - ES analysis deviations accepted (L2): emoji tokens keep a trailing
    U+FE0E (Lucene ends the `<EMOJI>` token before it); South-East Asian scripts split per
    UAX#29 defaults; a lone `No` character (`²`) kept as a token; empty
    keyword values not indexed (ES indexes `""`); unknown analyzer /
    normalizer names in a mapping fall back to `standard` / verbatim on
    both sides (ES rejects the mapping); a `normalizer` on a `text` field
    is rejected as in ES; `term`/`prefix` on a `text` field still use the
    first search-analyzer term (ES does not analyse them); Java regex
    constructs without a `regex` crate equivalent (look-around,
    back-references, possessive quantifiers, `\p{InBlock}`) are rejected.
  - [x] Fuzzy semantics: OR over tokens (not AND), BM25 on expanded terms,
    `boost` honoured inside `match` objects (L1 `b746f0f`, tests `632c9fd`).
  - [x] `date_histogram` keys as epoch ms + `key_as_string` (request format,
    else field format) + empty buckets between first and last
    (`min_doc_count` 0); composite date source keys formatted or epoch ms
    (`72a32e6`).
  - [x] Avoid whole-index materialisation for the covered keyword sort,
    aggregation and `/version` paths.
    - [x] `/version` (`sort` SOURCE desc + `DATE_DECES.raw` desc, no query,
      size 1): term-dictionary walk with postings intersection, only the
      window hydrated; equal to the general path on 3 layouts
      (`72a32e6`). Not measured at 29 M.
    - [x] Bounded keyword sorts landed in #30 and the empty
      `function_score` aggregation with hits in #33. Other shapes
      remain subject to D1 and the A4 profile.
  - [ ] `@elastic` client 8.18.2: ship with `SURCH_ELASTIC_PRODUCT_COMPAT=1`
    in the matchID deployment (header required on every 2xx).
  - [x] Query corpus generator from `buildRequest.ts` + synthetic inputs,
    covering P1/P3/P4 link shapes (B1 used a simplified mapping):
    `scripts/matchid/gen-deces-backend-replay.ts` runs deces-backend's own
    `buildRequest` (tsx, no matchID node_modules) and freezes
    `tests/matchid_compat/replays/deces_backend.json` (17 requests: `q`,
    advanced, ranges, sort, page, scroll, `/agg`, one 50-row `_msearch`
    link chunk). Data: `slice-10000-backend.ndjson.gz`, the INSEE slice with
    the dataprep-derived fields (`scripts/matchid/enrich-deces-slice.ts`).
  - [x] ES 8.6.1 oracle gate on `deces_v2`: `es-oracle` pass 3 green on
    run 46526650529 (`3193c5e`): 17/17 requests, 0 divergence with
    `--strict-hits` (totals, every hit id in order, `_score` / `max_score`
    f32 bits and token text, aggregations, the 50 `_msearch` link
    responses). Pass 3 made blocking. History:
    (`--strict-hits`, non-blocking). First run 46487836465 (`0b3d69f`):
    17 requests, totals / hit order / aggregations identical to ES on all
    17 (50 `_msearch` responses included); `_score` bit-identical on 11.
    Score-only divergences on 6 (top hit): `q_name` 66.8868 vs 67.00348,
    `q_name_birthdate` 83.63121 vs 84.06389, `q_name_typo` 63.539127 vs
    63.54269, `q_last_name_only` 22.229494 vs 24.206966 (simple form:
    multi-token fuzzy `match` on PRENOMS_NOM / NOM / PRENOMS / PRENOM_NOM),
    `adv_name_birthcity_sex` 123.23574 vs 123.237144, `bulk_link_chunk_50`
    response 9: 25.860886 vs 25.860884 (2 ulp).
  - [x] Localise the 6 score gaps with ES `explain` (run 46489311724):
    Lucene 9.4.2 `BooleanQuery.rewrite` (flatten nested pure disjunctions,
    dedup SHOULD/MUST by boost sum, first clause keeps its TermStates) and
    `BooleanWeight.scorerSupplier` (SHOULD count == msm joins the
    conjunction). Scoring plan compiled once per query
    (`crates/surch-search/src/lucene_rewrite.rs`, `search.rs` `ScorePlan`):
    5 of 6 now bit-identical on the top hit (local, explains). Perf at 200 k
    (1 core, 4 GiB, deces-backend load, 2 runs each): search p50 7.9 -> 6.0
    ms, p95 58 -> 54 ms, link 366 -> 374 rows/s, peak memory unchanged
    (~535 MB). SciFact NDCG@10 0.6537 / Recall@10 0.8033 before and after.
  - [x] `adv_name_birthcity_sex`: ES counts documents whose keyword value is
    the empty string in `docCount` (`COMMUNE_NAISSANCE.raw` N=10000 vs
    Surch 9986); Surch rejects the empty term (`postings.rs`
    `PostingsError::EmptyTerm`). Fixed for the statistics
    (`keyword_value_count`, surch-index): 6/6 top hits bit-identical in
    `tests/l7_es_explain_parity.rs`. Residual: a `term` query on `""` still
    matches nothing (the empty term is not in the postings).
  - [x] Rerun es-oracle pass 3 on the merged scoring plan: 46498178536
    (`26e5b27`) 16/17, then 46526650529 (`3193c5e`) 17/17.
- [ ] L3 — 29.3 M campaign under caps 4.5 GiB / 1 core, ES vs Surch.
  - [x] Field-sort OOM fixed (`sort-topk`, `ff64f63` + review fixes
    `3b0f292`): a field-sorted search (deces `adv_last_sort_birthdate`)
    no longer hydrates every match; sort keys read 4096 sources at a
    time, top-K of from + size, window hydrated. Equivalence test vs the
    general path (4 layouts, chunk boundaries), keys without a total
    order decline. es-oracle 47686488344 unchanged (deces_backend 17/17,
    mapping_real 28/30 = known ES NPE). Local 28.9 M cap search (Docker,
    1 CPU, mem = swap = cap, persisted volume reopened, deces-backend-load
    c4/l2): 25eca75 OOM at 4608; ff64f63 PASS 4608 and 3584, FAIL 3328,
    3072 (OOM in the replay), 2560 (OOM at open); 3b0f292 PASS 4608
    (anon max 3256 MiB). A/B of the costly sort request: no regression
    3b0f292 vs ff64f63.
  - [x] Memory lot M1 (`mem-m1`, `8c870b8` + review tests): no roaring
    side table in disk mode (its two readers take the disk variants
    first). 28.9 M reopen: RssAnon 3.20 -> 2.46 GB, jemalloc allocated
    3.29 -> 2.55 GB, no reindex. es-oracle 47718179729 unchanged. GPT-6.2
    review: GO, test gaps F3/F4 closed.
  - [x] Memory lots M2 and M4 merged at `e0dfbed` and `44e9c69`.
    - [x] M2 coded (`mem-m2` `efec59a`): no run-sized zero norms column
      for fields without norms (merge), zero-only columns reopen empty.
    - [x] M4 coded (`mem-m4` `902d840`): `SURCH_IDMAP_DISK=1` keeps the id
      maps of a reopened index in `ids-*.ids` (streamed, hashed, checked
      at open), `pread` per hit, forward FST lazy, heap again on write.
    - [x] CI passed on the memory and shared-walk branches after
      the Rust 1.100 fix in `7cda3a9`.
    - [x] Candidate `mem-candidate` `16512bb` (fix + walk + M2 + M4), image
      built by GitHub. Reopen anon (28.9 M, 4608): 4a578ce 2.40 GB, M2
      1.90 GB, M2+M4 1.16 GB. Load A/B, 3 valid pairs vs 4a578ce: p95
      1 842 / 2 142 / 2 177 -> 1 431 / 1 235 / 1 384 ms, p50 243 / 237 / 245
      -> 335 / 251 / 347 ms (+30-60 ms on light forms, M4 pread per hit
      suspected), link ~50 -> 46.6-49.9 rows/s, anon end ~2 370 ->
      1 182-1 244 MiB. OOM floor under full load: PASS 2560, 2048, 1792
      (p95 1 236 ms), OOM 1536.
    - [x] Reviews (GPT-6.2): CI fix GO (merged `7cda3a9`), M2 GO (merged
      `e0dfbed`), M4 GO after three rounds (liveness bitsets, FST checked
      at open, block decode, one materialization at a time, generic 500
      reason; merged `44e9c69`), walk GO after three rounds (ordinals
      bound, memo bounded in bytes; merged `d67d919`). p50 cause isolated:
      without `SURCH_IDMAP_DISK` p50 259 ms, so the p50 rise is M4.
    - [x] Write after reopen at 28.9 M: rebuild_index of the whole index,
      OOM at 4608 on 4a578ce (heap) too: pre-existing, outside the
      read-only campaign path.
    - [x] M3 shipped under `SURCH_PREFIX_DISK=1` with a bounded prefix
      cache. The measured floor was 1536 MiB (see below).
    - [x] M3 fixes after the matchid review (`mem-m3` `508ff2a`): shared
      `Arc` sets, single fill per key, block reads, install identity
      (`Arc::ptr_eq`), isolated `_msearch` item faults, reopen log; CI and
      es-oracle 48173123575 (flags on) green; 28.9 M gates (parity 4-6
      chars cold/warm cache 0/64, floor 1792/1536 with pgmajfault, agg
      burst) passed on 508ff2a: parity 920/920 byte-identical to heap mode
      (cache 64 and cache 0), floor 1792 PASS (p95 1553 ms, link 32.2) and
      1536 PASS (p95 1901 ms, link 24.5), agg burst 0 error / 0 OOM. Image
      `sha256:cfffb16dc26aa23b5cf81498108d990fff90d8d858b06ea6a3165d4563d869b1`
      (revision label 508ff2a) handed to matchid for the read-only
      confirmation VM. The subsequent review led to the fixes below.
    - [x] GPT review of 508ff2a NO-GO (P0: destructive materialization on
      a failed read back, bytes changed after open served or re-encoded);
      fixed in `13ec69a` (per-list blake3 digest checked on every read
      back, typed error and lock released before the 500 on a refused
      write, filling slots never evicted, failed slots dropped, new tests);
      re-review #13.13 GO; merged in `5729a2f` (flag off by default). On
      the 13ec69a image: CI and es-oracle 48234284053 (flags on) = main,
      parity 920/920 byte-identical to heap mode, open time no slower than
      508ff2a (interleaved: 24 s and 22 s vs 48 s and 28 s at equal load).
    - [x] Before default-on, code (re-review P1/P2): failed and panicking
      reads published to every waiting reader then dropped, write-lock
      refusal tested, disk mode Unix-only, counted cohort tests; PR #27
      (`06a826d`) and PR #28 (`784000f`), GPT reviews #13.66 and #13.70 GO,
      no code obstacle left to default-on.
    - [x] Before default-on, measures: interleaved A/B at 1792 on a calm
      machine (load gate fixed: it compared loads as strings under the
      French locale). Round 1: 508ff2a p95 2157 ms, link 32.8; 13ec69a p95
      1808 ms, link 32.9, open 30 s (the 7452 ms run was machine load).
      Round 2: 508ff2a p95 1484 ms, link 40.6; 13ec69a p95 1329 ms, link
      42.1, open 28 s. All runs PASS (0 error, 0 OOM): the digest checks cost
      nothing measurable. Next: the default-on decision with matchid.
  - [ ] Heap mode (no flags) on in-bounds date prefixes at 28.9 M: peak
    10 GB on the parity replay, OOM under 4608 (DATE_DECES prefixes; the
    campaign corpus only sends 4-char DATE_NAISSANCE). M3 serves the same
    replay under 4608: M3 required for migration if the backend sends date
    prefixes.
  - [x] Out-of-bounds prefix on `index_prefixes` fields (3 or 7 chars on
    DATE_NAISSANCE / DATE_DECES) OOMs every image at 28.9 M under 4608
    (4a578ce heap: killed in 8-10 s): the decline falls back to the
    `_source` scan. Reachable from deces-backend (queries.ts:202 any date
    shorter than 8 chars, buildRequest.ts:54). Migration blocker, fixed
    as PR #29.
    - [x] Branch `prefix-out-of-bounds`, merged in `55c56be`
      (2026-12-10) on deepseek review GO, after six GPT rounds (#13.73,
      #13.85, #13.92, #13.94, #14.19 NO-GO; #14.28 one P1, fixed in
      `bbcc398`).
    - [x] Content: a date prefix outside the `index_prefixes` window
      reads the base field's terms (ES term expansion); checked reads
      with an ES-shaped 500 on read errors; root exact prefix: bounded
      top-K (score 1.0, as ES), bounded count, bounded field sort; the
      mixed `/_count` keeps main's path; the term dictionary is
      re-checked under the read guard (bounded retry) so a concurrent
      delete cannot answer a wrong count.
    - [x] Proof at 28.9 M, 4608 MiB, 1 CPU, flags IDMAP+PREFIX on
      `bbcc398`: deces-backend shapes all 200, 0 OOM (prefix + sort
      2.4 s, `/_count` prefix 180 ms); prefixes of 1, 2, 3 and 7 chars
      identical to the previous round; parity 920/920 without diff (root
      prefix `_score` null -> 1.0, as ES).
  - [x] Keyword field sort OOM (matchID run D, 2026-12-10): the replay
    of real production queries killed `508ff2a` at 4608 MiB on a
    name-sorted conjunction with an empty result (match SEXE + exact
    birth date + birth code + names, sort [NOM.raw, PRENOM.raw]; ES:
    0 hits in 28 ms; Surch 1.0 -> 4.5 GiB in 22 s). Cause: whole-index
    per-document sort maps built before the query intersection, plus
    `_source` hydration.
    - [x] Branch `keyword-sort-topk`, merged in `1fd9812` on deepseek
      review GO (round 1 NO-GO: quadratic column re-read, fixed).
    - [x] Content: sort after the full matching set, empty set answered
      at once, from+size top-N from the write-time keyword columns, each
      column read once per request; requests without a keyword sort keep
      main's path.
    - [x] Proof at 28.9 M, 4608 MiB vs main `bbcc398`: run D shape OOM
      -> 7 ms, sex sorted by name OOM -> 2.9 s, birthDate sorted by name
      23.5 s -> 0.22 s, deep page 25 s -> 0.29 s, shapes without a name
      sort unchanged (birthDate alone 5 ms, birthDate+names 1.0 s);
      parity 920/920 without diff; at 1792 and 1536 MiB the 12 measured
      shapes answer 200 without OOM (date sorts 3.5-6x slower at 1536).
  - [x] Run E (matchid confirmation VM, 2026-12-10 night): image
    `sha256:ade659383dca591e4d587304228cd66bda6a03faffab2abe638e0454d349cb22`
    (revision `1fd9812`), flags IDMAP+PREFIX, caps 1792 / 4608 / 10240
    (1536 optional); verdict by matchid on 2026-12-11 18:00 Paris; image
    frozen until then. Matchid run E result on image `1fd9812`: memory
    floor Surch 1536 MiB (round 1329 s vs reference 544 s, 2.44x) vs
    Elasticsearch 6144 MiB (4608 "slow"), ratio 0.25; date prefixes
    1/2/3/7 chars: Surch 40/40 HTTP 200 (max 4.1 s), ES 30/40 5xx; no
    name-sorted request kills Surch; real latency before the deaths
    p50 38.6 ms, p95 859 ms over 1 959 requests. New killer: two real
    GET /agg requests killed Surch (OOM at 4608 MiB): composite
    [NOM.raw, COMMUNE_NAISSANCE.raw] + two cardinalities on a fuzzy name
    query matching 509 and 69 documents.
  - [x] Run E killer fixed: PR #32 (branch `agg-matched-set`), merged
    in `b3b79e2` on GPT review GO (two NO-GO rounds before on large-set
    memory/CPU regressions, closed by reducing scope). Cause: below
    `DOC_VALUES_MIN_MATCHED` (2 048) the doc-values path declined and
    the general path built one whole-index projection per aggregated
    sub-field before aggregating a few hundred documents. Fix: at most
    2 048 matched documents (`SMALL_MATCHED_SET_MAX`), aggregations and
    sort projections read only the matched documents (one selective
    reader per segment and field, an out-of-range dictionary code
    answers the 500); above, main's path unchanged. Proof at 28.9 M,
    4608 MiB, 1 CPU: the two real requests replayed unchanged answer
    200 in 0.97 s and 0.85 s, totals 509 and 69 equal to Elasticsearch
    (before: OOM 4/4 in about 20 s); parity 920/920 without diff;
    interleaved A/B against main on a calm host equivalent (date alone,
    date + names, date sorted by name, S2, S3); composite 20 pages
    p50 4.1 s (main 3.8 s). Candidate image proposed to matchid:
    `sha256:00e80b6fa2a6926e8753d511d7dc5a37eb8676c0f834c5aa66f209c968d7fb54`
    (revision `b3b79e2`).
  - [ ] Pre-existing on main, separate lot (low priority):
    prefix_counts bitset words (3.45 MiB at 28.9 M), mixed-sort
    snapshots of whole segment columns, top-level fields vocabulary,
    dictionary load capped by entries not bytes, whole-column readers
    that can panic or hide a read error on a corrupt column.
  - [x] LICENSE (Apache-2.0, official text) and NOTICE (code ported
    from Apache Lucene) added on main (`c4fa4b0`), owner decision
    2026-12-11.
  - [x] Composite aggregation page bounded by the page size: PR #31
    (branch `composite-agg-page`), merged in `1225552` on deepseek review
    GO. One page keeps only the `size` smallest keys after `after`
    (integer ranks packed into a u128, bounded hash table and max-heap)
    instead of counting every key combination; a search with
    aggregations and `size > 0` on `match_all` is served from doc values
    with only the hit window loaded. Proof at 28.9 M, 4608 MiB, sex x
    lastName, 85 pages: p50 7.4 s -> 3.9 s, p95 10.0 s -> 4.0 s, max
    12.7 s -> 5.8 s; `match_all` + aggs + 20 hits OOM -> 65 ms; parity
    920/920 without diff.
  - [ ] Reassess composite paging under A4 using the
    [owner replay](#owner-replay) before prioritising further work.
  - [x] PR #33 (`692a7b4`, GPT review GO) extends the whole-index
    constant-score shortcut to aggregations with hits for the empty
    `function_score` shape with `min_score: 0`. At 28.9 M docs, previous
    main OOMed at 44 s and PR #33 answered HTTP 200 in 108 ms. Frozen
    Surch reference parity was 920/920.
  - [ ] Test temp dirs fix coded (`test-tempdir-cleanup` `b158d59`), build
    pending.
  - [x] Historical bulk-link baseline (1.36–2.16 rows/s vs 30.5 on vm1),
    superseded by the measurements below and the current CSV gate.
    Measured on the 28.9 M index, 1 CPU, 4608 MiB, 100 link rows, single
    stream (cold = fresh container), surch baseline `3b0f292`:
    cold 24-51 s, warm 19.9-22.1 s.
    - [x] Link lot 1 (`28a19e4` + review `dd849e9`, design
      `.remote/link-design.md`): restricted candidate recall (sorted
      vectors, leaves restricted to `within`, sequential bool
      resolution). Warm 9.5 s (95 ms per row); cold unchanged.
    - [x] Link lot 2 (`f803627` + review `6d077c0`): the birth-year
      `prefix` is exact (`prefix_is_exact`) and scored from its postings,
      so link rows leave the general path. Cold 79.9 -> 30.7 s (disk
      reads 1.24 -> 0.27 GB), warm 9.7 -> 8.3 s.
    - [x] Cold cost re-measured with the page cache evicted before each
      run (host load 3-12): the open reads 31-33 GB and leaves the
      postings resident, so 100 link rows read nothing more from disk;
      the former "cold" figures (30.7 s) measured disk contention of the
      loaded host.
    - [x] Link lot 5 (branch `link-lot5`, `1c7480d`, block-skipping
      restricted reads of fuzzy expansions) REJECTED, not merged: no
      disk read to save; concurrent replay (calm host, cache evicted)
      link 10.6 vs 13.9 rows/s, search p95 5.04 vs 3.20 s against main.
    - [x] Link lot 3 (`c6dc66d` + review fix): each fuzzy clause is
      expanded once per query (candidate resolution hands its expansions
      to scoring). Diagnosis (branch `link-diag2`): expansion was ~56 of
      ~72 ms CPU per row, computed twice. 100 rows warm 8.0 -> 4.3 s,
      score 35 -> 5.7 ms per row. Concurrent replay A-B-A-B (4608 MiB,
      cache evicted): link 14.37 / 21.41 / 13.32 rows/s (main / lot 3 /
      main), search p95 3.20 / 3.40 / 3.55 s (load noise; a loaded lot 3
      run gave 4.94 s). es-oracle unchanged. GPT-6.2 review: F2 key
      collision and F3 borrow fixed; F1 (one snapshot for candidates and
      scoring) tracked below.
    - [ ] One read snapshot for candidate resolution and scoring (lot 3
      review F1, pre-existing: separate read guards, a concurrent refresh
      in between mixes generations).
    - [x] Fuzzy expansion walk (`9889f14`, `84d33cd`). Initially, 2-edit
      name tokens cost 17.9 ms each, 238 k transitions over 8 segment
      walks, raw hits x3.8 the unique terms; dates and 1-edit tokens are
      negligible; per-chunk cache hit rate only 10 % (40 % over 2 500
      rows).
      - [x] Compiled fuzzy automaton (branch `fuzzy-dfa2`, `333b08a` +
        review `f2551be`): per-query transition table over canonical
        char-boundary states, same hits and order. 100 rows warm 4.29 ->
        3.97 s. Concurrent replay A-B-A-B (4608 MiB, cache evicted) vs
        main `6b030a1`: link 19.71 / 25.26 / 20.02 / 26.73 rows/s, search
        p95 3.66 / 4.39 / 3.36 / 3.26 s (the 4.39 run opened in 87 s on a
        loaded host), anon 2.29-2.35 GB both. es-oracle unchanged. GPT-6.2
        review: GO, 5 minor items fixed.
      - [x] Merged per-field dictionary for the fuzzy walk (branch
        `fuzzy-union`): lazy `fst::Set` union of the segment keys per
        field (only when at least two segments hold it), cache cleared on
        every segment mutation, RAII byte budget (32 MiB per field, 96 MiB
        total). On the 28.9 M index: NOM 4.2 MB / 896 k terms, PRENOMS_NOM
        5.0 MB / 1.08 M terms, PRENOMS 1.2 MB / 255 k terms, about 2 s each
        to build once after open. 100 rows warm 3.97 -> 2.51 s. Concurrent
        replay A-B-A-B vs the DFA alone: link 26.11 / 45.39 / 21.48 / 49.62
        rows/s, search p95 4.99 / 4.10 / 8.61 / 2.94 s (the 8.61 run on a
        load-11 host), anon end 2.35 -> 2.37-2.42 GB. On by default;
        `SURCH_FUZZY_UNION=0` turns it off. es-oracle with
        `SURCH_FLUSH_BUDGET_BYTES=1 SURCH_MERGE_FANIN=0` and the union
        on: unchanged (17/17), but the oracle corpus still loads as one
        segment, so union equivalence rests on the multi-segment unit
        tests. Workspace 1165 tests green.
    - [ ] Open-time read amplification (31-33 GB for an 11 GB volume,
      25 s calm, 114-189 s loaded): see docs/ops/volume-breakdown-29m.md.
    - [x] Cost-led resolution landed in #34. PR #55 extends it to
      all-required `should` conjunctions.
    - [ ] ES compat gap (lot 2 review F1, pre-existing): `prefix` options
      `boost`, `rewrite`, `case_insensitive` are dropped by the parser.
    - [x] Concurrent replay (`--concurrency 4 --link-concurrency 2`, 4608
      MiB, back to back, host load 24-51): `881bdb8` vs `3b0f292`, both
      PASS (0 error, no OOM, count intact). Link 8 vs 2.53 rows/s; search
      p50/p95/p99 1.88/9.77/26.8 s vs 2.65/15.96/37.4 s; anon 2.3 vs
      3.0-3.1 GB. Still 3.8x below ES on link (30.5 rows/s, vm1).
      Calm host (load 2-6, cache evicted): `881bdb8` link 13.9 rows/s,
      search p50/p95/p99 0.85/3.20/8.5 s, open 25 s, anon 2.3 GB; i.e.
      link 2.2x below ES, search p95 1.45x ES (2.2 s on vm1, other host).
    Diagnosis `.remote/link-diag.md`: ~170 ms CPU per row in the fuzzy
    name/date query itself (not _source, function_score or _msearch),
    0.4-8 s cold; anon ~3.1 GiB leaves ~1.2 GiB page cache at 4608.
    Levers: fuzzy query CPU, resident memory (design M1/M2).
  - [x] Historical field-sort latency baseline (p95 4.5–12.5 s vs 2.2 s
    on vm1 under load), superseded by the ordered term walk (`4a578ce`)
    and later VM runs.
    - [x] Lot 0, per-phase timings of the field-sort top-K (`bd7339b`):
      on 50 `adv_last_sort_birthdate` requests (28.8 k matches each),
      96% of the time read every match's `_source` for its sort key
      (116.6 of 121.8 s cold), scoring 0.5 s.
    - [x] Lot 1, ordered term walk (branch `sort-postings`): a single
      clause on an undotted keyword/date field without normalizer or
      `ignore_above`, certified `DocValueKind::String` at index time
      (rechecked under the walk's read), walks the field's terms in
      bytes order, intersecting postings with the scored matches; ties by
      id, missing last; only the window hydrated; metadata posting budget
      (256 per match, at least 2^20) else the `_source` key path;
      `SURCH_ORDERED_SORT=0` switch. 50 sorted requests: 121.8 -> 11.9 s
      cold, 68.2 -> 2.1 s warm. Full concurrent replay at 28.9 M (4608
      MiB, cache evicted), vs main `84d33cd` (3.10 / 3.29 s, 44.5 /
      31.2 rows/s): search p95 **2.06 / 2.08 s** (p99 2.71 / 2.72 s),
      link 51.9 / 51.8 rows/s, anon end 2.37 GB, PASS, no OOM.
    - [x] Explicit `null` sort values: the general path compared `null`
      `Equal` to every value and panicked (`comparison function does not
      correctly implement a total order`); a `null` is now a missing
      value, last in both orders. es-oracle pass 5 (`null_sort.json`,
      strict hits): crash before, 7/7 after.
    - GPT-6.2 reviews: NO-GO (4 blockers), NO-GO (3), NO-GO residual
      (certificate timing), each fixed; 1167 workspace tests green.
    - [ ] Revisit aggregation columns only if justified by A4.
      - [x] Diagnosis (2026-12-07, image `4a578ce`, 28.9 M, 1 CPU,
        4 608 MiB, 50 load-corpus rows per form, one request at a time):
        above `DOC_VALUES_MIN_MATCHED` (2 048) the doc-values aggregation
        walks the field's whole postings, a fixed cost whatever the
        matched count (warm ~1.4 s `agg_last_sex_birthdate`, ~0.9 s
        `agg_q_departments`, 3.7 k as 430 k matched); below it the
        general path answers in ~20 ms. `adv_name_birthcity_sex` is
        fuzzy recall (generic path, 0.46 s recall + 0.15 s scoring per row).
      - [x] Threshold raise rejected (branch `agg-threshold`, `f54be2f`,
        deleted): isolated, `index/2048` (14 k) cut the warm medians
        (1 404 -> 105 ms, 853 -> 128 ms) at an unchanged p95; under the
        load test (same image, A/B by env, twice) search p95 2.28 / 2.48 s
        at 2 048 vs 10.3 / 9.9 s at 14 k, agg forms p95 20-31 s: the
        general path's random `_source` reads thrash the page cache at
        4 608 MiB while the sequential walk stays cached. (Host load
        16-31 from other sessions during the runs: A/B interleaved.)
      - [x] Design: per-document code columns for an explicit list of
        aggregated fields (`.remote/agg-columns-design.md`, draft 2);
        design review 1 (ChatGPT 6.2 xhigh): GO with corrections, P0
        folded into draft 2 (explicit field list, read strategy by pages
        touched, semantic equivalence, seal / merge / reload consistency,
        sentinel-aware widths, absolute gates).
      - [x] Read the real dict sizes of the five fields at 28.9 M
        (2026-12-08, image `4a578ce`, exact `cardinality` over the whole
        index): `SEXE` 2, `DATE_NAISSANCE_NORM` 52 582,
        `DEPARTEMENT_NAISSANCE` 110, `DEPARTEMENT_DECES` 113, `AGE_DECES`
        126. Widths with the sentinel: u8 for four fields (SEXE 2 bits
        once bit-packed), u16 for the date (52 583 <= 65 535; per-segment
        dicts are subsets). Columns ~174 MB on disk. Missing-value counts
        not read (`missing` aggregation not implemented in Surch).
      - [x] Prior lever found while sizing: each aggregation re-walked its
        field (agg_last 4 walks, agg_q 6; one full walk ~200-250 ms) and
        each composite source allocated a dense `u32` per index document.
        Branch `agg-shared-walk` (`236ff45`): one walk per field per
        request, ordinals only for composite fields, once per field.
        Per request (50 rows, warm): agg_last p95 1 474 -> 730 ms,
        agg_q 976 -> 512 ms. Load test, 3 valid interleaved pairs (load
        guard: start < 20, in-run pause > 24, paused runs discarded):
        search p95 base 2 992 / 3 333 / 2 524 ms vs branch 1 462 / 1 725 /
        1 376 ms; agg_last p95 3.4-4.1 s -> 1.9-2.2 s, agg_q 3.6-3.8 s ->
        1.6-2.7 s; link base 15.0 / 44.6 / 47.9 vs branch 41.6 / 42.1 /
        42.5 rows/s (link path untouched; base spread is host noise);
        no OOM, anon end 2.37-2.42 GB. Absolute gates met by the branch.
      - [x] Shared-walk review GO and merge `d67d919`.
      - [ ] Branch `agg-columns`: write-time columns (seal, merge, spill,
        reload, META), narrowed codes, setting `index.surch.agg_columns`.
      - [ ] Sparse reader (pages touched -> sparse / merged / sequential)
        and doc-values aggregation path on the columns.
      - [ ] Property tests: column path == postings walk == `_source`.
      - [ ] Re-index the 28.9 M volume with the setting; load test A/B vs
        `4a578ce`, >= 5 interleaved pairs, refaults / PSI recorded;
        absolute gates (p95 <= 2.31 s, link >= 30.5 rows/s, no OOM).
      - [ ] Code review, then merge; image only after the matchID campaign.
    - [x] Candidate image sent to matchid (2026-12-07): main `4a578ce`,
      `ghcr.io/rhanka/surch@sha256:e6d4355b…`; confirmation replay on the
      exact image: search p95 2.07 s, p99 2.75 s, link 50.4 rows/s, anon
      end 2.37 GB, 28 917 511 docs, 0 errors, no OOM.
    - [x] matchID ran the paired comparison in campaign v1.
    - [x] matchID campaign v1 results (2026-12-08, image `e6d4355b`, Scaleway
      1 CPU / 4608 MiB, 28.9 M; matchID `campaign-v1/analysis-{a,b}.md`):
      indexing 30x500 1.055x ES (serial 0.897x); search p95 1.121x ES
      (2 753 ms), forms over 1.05: agg_last_sex_birthdate 1.65x,
      adv_name_no_fuzzy 1.49x, adv_name_birthcity_sex 1.24x,
      agg_q_departments 1.22x, adv_name_typo 1.15x; p50 0.54x; link 1.21x
      (37.5 rows/s on B'); memory floor 3 072 MiB (OOM at 2 560, anon
      ~2.55 GiB), ES <= 1 GiB (not a valid floor: host cache), ratio >= 3;
      parity 53/62 HTTP identical, 0 diff attributable to Surch, birthDate
      cardinality 7 038 vs 7 067 (ES HLL++ above 3 000 distinct). Verdict:
      NO-GO on the owner bar; owner decision 2026-12-11.
  - [ ] Retest broad non-top-K queries on the candidate after the date
    prefix and aggregation fixes in #29 and #32.
  - [ ] Real query mix per form (search, link, aggs), no aggregate ratio.
  - [ ] Memory breakdown (anon, file cache) and reduction if over budget.
  - [ ] Infra: ephemeral VM (owner decision), destroyed after each run.
  - [ ] Test temp dirs removed at test end: `tests/slm.rs`,
    `tests/snapshot_es_api.rs`, `snapshot_es/repository.rs` and
    `persist.rs` test helpers leave one directory per test (~950 left in
    the lane TMPDIR, removed 2026-12-08); a guard that deletes on drop.
- [ ] L4 — Monthly reload path.
  - [x] `POST /_aliases` atomic across actions (single lock), `remove_index`
    action, `index: "*"` wildcard in remove: `4c1a83e`.
  - [x] Alias persistence across restart: `ALIASES` file of L6 step 1
    (`3191623`), re-checked after a restore + swap + restart by
    `tests/snapshot_v2.rs` (L6.2).
  - [x] `_restore` `rename_pattern` / `rename_replacement` (Java
    `replaceAll` syntax), `indices` filter, `ignore_unavailable`,
    `include_aliases`, `index_settings` / `ignore_index_settings` (ES
    unmodifiable list), `wait_for_completion=false` in the background:
    `f249b7f`, integrated in `a65add8`.
  - [x] S3 repo settings parity (`path_style_access`, `protocol`,
    `readonly`, `endpoint`, `region`, `client`, `buffer_size` multipart),
    credentials from `SURCH_S3_CLIENT_<NAME>_ACCESS_KEY` /
    `_SECRET_KEY` then `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY`:
    `f249b7f`; S3 runtime that never drove IO fixed + in-process S3 mock
    wire test: `0099a6f`. Doc: `docs/ops/snapshot-v2.md`.
  - [x] `_cluster/health/<idx>?wait_for_status=green&timeout=` (ES 408 red
    on timeout for a missing index), `PUT/GET /<idx>/_settings`,
    `GET /<idx>/_doc/<id>` (the Job's marker read was a 405): `f249b7f`.
  - [ ] Verify explicit restore-marker refresh under crash in C3.
    `ffcc216` added idle auto-commit, leaving a durability window before
    commit (see `docs/ops/snapshot-v2.md`).
  - [ ] Offline build → S3 → restore → alias swap timed at 29.3 M (200 k
    local fs measurement only, `docs/ops/snapshot-v2.md`).
- [ ] L5 — Compare backend outputs with ES under D3. The wider multi-engine
  study is deferred. Tie-equivalent results with verified ties are accepted.
- [x] L6 — Persistent reopen shipped in `8504241` and segment snapshots
  in `a65add8`. C3 owns full-scale restart and rollback qualification.
  - [x] Segment files + atomic manifest in a data directory; reopen at
    startup (FST, term entries, block directories, doc maps, live docs,
    mapping, settings, aliases). Step 1 on branch
    `worktree-agent-ae0f04c13f8ade733`: `9c3b335` (framed blake3 files,
    segment / term-dictionary encode + reopen), `3191623`
    (`SURCH_DATA_DIR`, manifest per index, persist on refresh / create /
    mapping / alias / delete, crash recovery, round-trip + crash +
    version tests), `e42da5b` (ops doc), `f19d8ad` (out-of-refresh
    commit seals pending writes, fallocate retry guard). Layout and
    crash-safety argument:
    `docs/ops/persistence.md`. 200 k local proof: restart to first query
    46 ms, responses identical, RSS after reopen 30.8 MiB.
  - Operational limits include no translog and expensive rebuilds on
    writes after reopen. The release uses offline builds and explicit
    refreshes. See `docs/ops/persistence.md` for the META 5 upgrade.
  - [x] Snapshot = copy of sealed segment files (S3 artefact built offline,
    loaded without re-indexing): L6.2 format v2, blake3-addressed blobs
    (dedup across snapshots, GC on delete), staging + atomic rename
    restore, v1 logical snapshots still readable: `f249b7f`, `0099a6f`.
    Gate `tests/snapshot_v2.rs` (exact matchID Job body, byte-identical
    searches, 0 term dictionary built) + `tests/snapshot_v2_s3_mock.rs`.
    Merged in `a65add8`.
  - [x] `_restore` commits the restored index (v2: committed before going
    live; v1: re-ingest + `_refresh`): `f249b7f`.
  - [ ] Proof: restart at 29 M under the target caps, time to first query.
- [x] L7 — Lucene score arithmetic merged in `ea8cf48`. ES 8.6.1
  verified the backend slice after the rewrite and statistics fixes.
  - [x] BM25 kernel in strict f32 as Lucene 9.4.2 `BM25Similarity` (idf,
    `avgFieldLength`, `LENGTH_TABLE` norm cache, `weight - weight / (1f +
    freq * normInverse)`): `6805d18`. Finding: ES 8.6.1's default similarity
    is `LegacyBM25Similarity`, which passes `boost * (1 + k1)` to Lucene
    (`SimilarityService.java:48`, `LegacyBM25Similarity.java:66-67`), so ES
    scores KEEP the `(k1+1)` factor; the "~2.2x" premise was wrong and the
    `min_score: 5` result sets were already on the right scale (deces_v1
    replay: totals and the 50-hit order are unchanged by L7).
  - [x] Boolean combination (`ConjunctionScorer` / `DisjunctionSumScorer` /
    `WANDScorer` double sum then `(float)`, `ReqOptSumScorer` float add,
    FILTER-only `0`, empty `bool` = `match_all`), top-down boost threading,
    duplicate-token weight boost, constant-score clauses, numeric `match`
    constant, keyword `freq = 1` / no norms, multi-field sub-field stats
    (`NOM.raw`), `min_score` as float, MaxScore admission on the suffix
    bound compared in f32, fused / streamed paths rounded once: `70d3e6a`.
  - [x] Fuzzy `TopTermsBlendedFreqScoringRewrite`: per-term boost
    `1.0f - (float) ed / (float) min(cp(term), termLength)` (clamped `>= 0`
    at clause build), blended df = max, SHOULD double sum: `70d3e6a`
    (scoring) + `d3a2694` (tests).
  - [x] `function_score` arithmetic as ES 8.6.1 (`CombineFunction` in
    double then float, `LOG1P = log10`, AVG over weights; no-function
    wrapper threads its boost): `70d3e6a` + `e9a74a0` (tests).
  - [x] `_score` / `max_score` serialized as Jackson 2.13.3 +
    JDK 19.0.1 `Float.toString` (`1.0E-4`, `0.33333334`, `1.2345678E7`):
    `07264ec`.
  - [x] Supersede tie-order reindexing with verified tie equivalence.
    D1 mutation tests cover changes in tie membership.
  - [x] Differential gate specified (request list, comparator spec in Rust
    `b1_oracle`, explain-leaf localisation):
    `docs/wp-d-matchid/l7-score-parity-gate.md`.
  - [x] `b1_oracle --strict-hits`: hit order, `_score` / `max_score` bits
    and token text, `_msearch` per response (unit tests, no network).
  - [x] Strict hits and score bits passed 17/17 on ES run `46526650529`.
    Explain localisation and the 6/6 top-hit check are recorded under L2.
  - [ ] Residuals (gate doc §6): 3+ non-power-of-two boost products,
    repeated keyword value in one doc; `match_phrase` bag-of-words (not
    emitted by deces-backend). Root `match_all` `_score` and hit key order
    closed by L2b `72a32e6`.

## Out of scope

- `script_score`, `random_score`, `linear`/`exp` decay unless
  `buildRequest.ts` uses them.
- Any write to matchID clusters or the k8s migration.

## Merge status

- [x] L0, indexed search, response and analysis changes, aliases,
  persistence, snapshots and scoring are on `main` as recorded above.
- [x] PRs #53–55 landed through `6f21b85`.
- [x] C1 merged in PR #56 (`61255bb`). Segment merges now fail closed.
  Parity against pre-merge `main` stayed at 920/920 on the 28.9 M document
  benchmark volume. [Finalisation](finalisation.md) records the review,
  tests and open acceptance gates.
- [x] D1 (#58, `090cabd`) and D2 (#59, `b186880`) merged. The oracle checks
  each `_msearch` item and both mapping legs block on divergence. The
  features explicitly refused by D2 had no overlap with the keys in
  292 matchID `_msearch` bodies and 17,782 production request shapes.
- [x] C2 (#60, `dec0ee3`) and the C3 recovery code (#61, `32d9ebe`)
  merged. Signing and the [VM recovery drill](../docs/ops/recovery-rollback.md)
  remain open.
- [x] A2 (#62, `d328736`), A3 (#65, `30c85e8`) and A3b (#66, `1c965ad`)
  merged. The [execution plan](exec-lot.md#gates) tracks full-scale
  scroll RSS and admission separately from the frozen A3 replay.
