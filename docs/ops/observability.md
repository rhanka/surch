# Observability

Surch exposes three classes of operational signals.

## 1. Prometheus metrics (live, scraped)

- Endpoint: `GET /_prometheus_metrics` on every Surch node, plain text
  exposition format.
- Counters / histograms are declared in `crates/surch-api/src/metrics.rs`.
  Notable series:
  - `surch_search_requests_total{index,outcome}`
  - `surch_search_duration_seconds{index}`
  - `surch_bulk_documents_total{index,outcome}`
  - `surch_cache_hits_total{index,kind}` (per-index LRU response cache).
  - `surch_search_cancelled_total{cause}`: searches stopped before their end
    (`client_disconnected`, `server_deadline`, `memory_limit`).
  - `surch_search_executor_queue_depth`: waiting HTTP requests.
    An `_msearch` envelope counts as one request.
  - `surch_search_executor_open_envelopes`: promoted `_msearch` envelopes
    still holding their reservation.
  - `surch_search_waited_total{endpoint}` and
    `surch_search_queue_abandoned_total{endpoint}`: HTTP requests that entered
    the waiting queue and those whose clients disconnected while waiting.
  - `surch_search_rejected_total{endpoint,reason}`: HTTP search rejections,
    including `queue_wait` for expiry and `shutdown` for server shutdown.
  - `surch_search_queue_wait_seconds`: wait recorded for jobs that start on
    a worker, including `_msearch` parsing and children. Read it with the
    rejection and abandonment counters to assess overload.
  - `surch_search_purge_seconds`: time a search worker spends returning its
    free pages to the OS after a request that held 64 MiB or more. The
    response is already sent; the worker is not available meanwhile.
- Scrape job for `prometheus.yml`:

  ```yaml
  - job_name: surch
    metrics_path: /_prometheus_metrics
    static_configs:
      - targets: ["surch.your-cluster:7700"]
  ```
- Since lot M6 the memory gauges of an index written with single-document
  requests are computed by the scrape, which reads every document of the index,
  at most a twentieth of the time. If a scrape of a large index times out, raise
  `scrape_timeout`: its metrics are missing for that scrape, not wrong.

## 2. Structured logs (live, stderr)

- Initialised on boot by `crates/surch-api/src/telemetry.rs::init_telemetry`.
- Subscriber: `tracing_subscriber::fmt` with `EnvFilter` driven by
  `RUST_LOG`.
- Default filter if `RUST_LOG` is unset: `info,surch_api=debug` — keeps
  third-party crates quiet while surfacing every Surch hot-path event.
- Override examples:
  - `RUST_LOG=warn` — only WARN/ERROR everywhere.
  - `RUST_LOG=info,surch_api::search=trace` — drill into one module.
  - `RUST_LOG=off` — silence entirely.

`init_telemetry` is idempotent (`OnceLock` guard), so test harnesses
that spawn multiple Tokio runtimes can call it without panicking.

## 3. Distributed traces (OTLP) — pending

`OTEL_EXPORTER_OTLP_ENDPOINT` is reserved. When set, `init_telemetry`
emits a `WARN` line acknowledging the endpoint and returns
`InitOutcome::FmtWithOtlpPending`. The OTLP/gRPC exporter itself
(via `opentelemetry-otlp` + `tracing-opentelemetry`) is **not wired
in this build** — that's tracked in the wp/c-ops backlog as a
round-8+ deliverable so the dependency surface stays small until a
real collector is provisioned.

Once the exporter ships, the same `init_telemetry` entry point will
add an OpenTelemetry layer alongside the `fmt` subscriber. No
caller-facing API change is expected.

### Roadmap

- Spans on the hot paths (`run_search`, `bulk_index`, `apply_bulk_op`,
  `snapshot::export`, `snapshot::import`) via `#[tracing::instrument]`.
- W3C trace-context propagation through an axum middleware that
  extracts `traceparent` and starts a root span per request.
- Sampler configurable via `OTEL_TRACES_SAMPLER_ARG`
  (`parent_based(trace_id_ratio_based(N))`).

## 4. Search attribution counters (`surch_dbg_*`)

Every search is answered by one of nine execution paths. These series say
which path answered, why the others refused, and how long each phase of the
answering attempt took. They are diagnostics (`surch_dbg_` prefix): not part
of the Elasticsearch surface, and their label values are closed sets — never
an index name, a field name or query text.

### 4.0 The switch: `SURCH_PHASE_METRICS`

Per-phase attribution costs clocks — two monotonic clock reads per measured
region, thousands of them in a term scan or a block walk. It is a benchmark
instrument, not a production one, so the whole apparatus is behind one
runtime switch:

| `SURCH_PHASE_METRICS` | behaviour |
| --- | --- |
| unset, `0`, or an invalid value (**the default**) | nothing is accumulated, no timer reads a clock (here or in `surch-index`'s postings decode), and the only series of this section that is emitted is `surch_search_path_total{path}` |
| `1` | the full per-path, per-phase attribution of 4.1 to 4.5 |

The flag is read **once** at startup, like `SURCH_SOURCE_FETCH_PARALLEL`
(`crates/surch-api/src/state.rs::phase_metrics_enabled`), and carried by
`AppState`, so every worker thread of the search pool sees the same value.
`SURCH_ORDERED_SORT`, `SURCH_SOURCE_FETCH_PROFILE`, `surch_score_ctx_load_us`,
`surch_fuzzy_expand_us`, `surch_postings_decoded` and `surch_blocks_decoded`
are **not** behind this switch: they predate Lot 0b and keep their names,
units, unconditional recording and cost.

With the switch off, a phase boundary costs one thread-local flag read — a
load and a predictable branch. Nothing is read or written per document and
nothing per posting: `surch-index` keeps its decode counters in ONE
thread-local cell, so a decoded payload pays the same one read and one write
it paid before Lot 0b and reads no clock, and the term scan reads the flag
once per walk instead of tallying a term it does not need to report.
`AppState::for_phase_metrics` (test only) flips the flag per state, so a test
suite exercises both modes in parallel in one process.

Units: time series are **microseconds** (`f64`), count series are **counts**,
`surch_dbg_temp_bytes` is **bytes**. The exporter
(`metrics-exporter-prometheus`) uses second-oriented default buckets, so read
the `_sum` and `_count` samples; `_sum / _count` is the mean of the requests
in which the phase actually ran. A phase that did not run emits no sample, so
absence of a `{path=...}` series means "that path never ran that phase",
not "it took 0 µs".

### 4.1 Answered path and refusals

| series | type | labels | meaning | emitted when |
| --- | --- | --- | --- | --- |
| `surch_search_path_total` | counter | `path` | the path that ANSWERED, once per search request; `path="error"` when the request failed before any path produced a response | always, switch or not |
| `surch_search_fallback_total` | counter | `path`, `reason` | one count per fast-path refusal, by refusing path and reason | `SURCH_PHASE_METRICS=1` |

`path` is one of `sorted_match_all_top`, `doc_values_aggs`,
`topk_exact_prefix`, `topk_search`, `topk_constant_match_all`,
`topk_exact_bool`, `topk_keyword_sort`, `topk_field_sort`, `general`.

`reason` is one of `multiple_indices`, `aggregations`, `highlight`,
`non_score_sort`, `score_sort`, `test_disabled`, `write_race`,
`non_keyword_sort`, `min_score`, `missing_query`, `unsupported_shape`,
`candidates_not_exact`, `candidates_unresolved`, `scoring_disabled`,
`scoring_needs_source`, `sort_field_unsupported`, `not_column_backed`,
`column_unavailable`, `source_kind_mixed`, `deleted_since_ranking`,
`window_too_large`, `read_unavailable`.

Both vocabularies are Rust enums in
`crates/surch-api/src/search_phases.rs` (`SearchPath`, `FallbackReason`), so
cardinality is bounded by 9 paths and 22 reasons. A request that a fast path
refuses after doing work records the work it did under that path *and* the
refusal, then the next path records its own: the phase series are
per-attempt, the `surch_search_path_total` series is per-answered-request.

### 4.2 Per-path phases

All of these carry the `path` label of the path executing the phase, and
all of them are emitted only with `SURCH_PHASE_METRICS=1` (4.0).

| series | unit | meaning |
| --- | --- | --- |
| `surch_dbg_generic_recall_us` | µs | candidate resolution (postings recall) of the request, outermost resolver call only; recursion is not re-timed |
| `surch_dbg_recall_candidates` | count | candidates the resolver returned |
| `surch_dbg_candidates_before` | count | candidates entering a restriction step |
| `surch_dbg_candidates_after` | count | candidates kept by that restriction step |
| `surch_dbg_source_verify_us` | µs | `_source` re-check of a candidate set that is only a superset |
| `surch_dbg_source_verify_reads` | count | documents read from `_source` for that re-check |
| `surch_dbg_scoring_us` | µs | scoring loop (the score path's own scoring, under its path label) |
| `surch_dbg_sort_keys_us` | µs | sort-key extraction |
| `surch_dbg_selection_us` | µs | top-K selection / window pick |
| `surch_dbg_hydration_us` | µs | `_source` hydration of the window and hit building |
| `surch_dbg_temp_bytes` | bytes | peak temporary bytes of the search (see 4.4) |

Which path records what today: `topk_exact_bool` records recall, source
verify, candidates before/after, scoring, selection and hydration;
`topk_keyword_sort` records recall, scoring, sort keys, selection and
hydration; `topk_field_sort` records the same phases through its own legacy
timers (4.5); `general` records recall, plus source verify and the
before/after counts when a `range`/geo clause restricts the candidate set.
`sorted_match_all_top`, `doc_values_aggs`, `topk_exact_prefix`,
`topk_search` and `topk_constant_match_all` resolve their candidates without
the shared resolver, so they report `surch_search_path_total` but no phase
series. Nothing records a phase it did not run.

### 4.3 Request-level work (no `path` label)

These belong to the resolver or the postings reader, which several paths
share, so they are request totals rather than per-path figures. Emitted only
with `SURCH_PHASE_METRICS=1` (4.0).

| series | unit | meaning |
| --- | --- | --- |
| `surch_dbg_postings_terms_visited` | count | dictionary terms examined (term scan) |
| `surch_dbg_postings_terms_accepted` | count | of those, the terms whose postings were read |
| `surch_dbg_postings_visited` | count | posting entries read |
| `surch_dbg_postings_decode_us` | µs | postings payload decode, whole request |
| `surch_dbg_postings_validate_us` | µs | postings encoding validation, whole request |
| `surch_dbg_fuzzy_expansions` | count | fuzzy terms expanded |
| `surch_dbg_fuzzy_postings_union_us` | µs | union of the per-expansion posting sets |
| `surch_dbg_fuzzy_dedup_us` | µs | dedup of that union |
| `surch_dbg_fuzzy_tokens_union_us` | µs | union of fuzzy tokens per position |
| `surch_dbg_fuzzy_tokens_intersect_us` | µs | intersection of those token sets |
| `surch_dbg_msm_conjunction_total` | count | all-required `should` conjunctions the resolver folded |
| `surch_dbg_msm_cheap_df` | count | summed df of the cheapest pooled clause of those conjunctions |
| `surch_dbg_msm_expensive_df` | count | summed df of the most expensive pooled clause |
| `surch_dbg_msm_cheap_ids` | count | ids the cheapest clause left in play |
| `surch_dbg_msm_probe_terms` | count | fuzzy expansion terms resolved with `within` = the ids so far |
| `surch_dbg_msm_blocks` | count | postings blocks decoded by the conjunction |

The four fuzzy step series keep their names and their meaning under the
adaptive union of lot 6b, but not every regime pays every step separately:

- `surch_dbg_fuzzy_postings_union_us` is the accumulation of one token's
  expansions — every ascending block appended to ONE buffer (the frozen
  reduction and the low-df regime alike), the `within` restriction of that
  buffer, or the bitmap fill of the dense regime (all three pay it). The
  per-block callback is `O(block)` by contract: nothing re-walks the ids an
  earlier block appended, and nothing restarts a candidate cursor.
- `surch_dbg_fuzzy_dedup_us` is the separate de-duplication pass a sparse token
  pays at most ONCE, and only when its blocks did not arrive in order (sort
  plus `dedup`, exactly what the frozen reduction paid); a token whose
  expansions arrive ordered sorts nothing. The dense regime cannot duplicate a
  doc at all and reports the ascending walk that materialises the unique ids —
  once for the whole clause, after the last token, never once per token.
- `surch_dbg_fuzzy_tokens_union_us` and `surch_dbg_fuzzy_tokens_intersect_us`
  are one token folded into its clause: a word-wise pass over the accumulation
  bitmaps when both sides are dense (a clause with several dense tokens pays
  one pass per extra token), the ordered merge or intersection of the id
  vectors otherwise, or a filter of the sparse side against the bitmap when
  the two shapes mix.
- The dense regime is taken above `max_doc / 32` summed postings of a token
  (`max_doc / 32` ≈ 903 k at 28.9 M documents, lot 6b.4); below it the clause
  is the pre-6b append/sort/dedup, so it never materialises a buffer
  proportional to the address range. Its two bitmaps belong to the SEARCH:
  one pair for every fuzzy clause of the request, allocated once and zeroed
  only over the words the previous clause set.

The `surch_dbg_msm_*` series are the folded conjunction's own work. A
request whose `should` is all-required (`minimum_should_match ==
should.len()`) resolves its clauses cheapest-first against the ids the
preceding clauses left, instead of materialising every clause whole. The
series are REQUEST TOTALS summed over the conjunctions that request folded:
`surch_dbg_msm_conjunction_total` counts those conjunctions, so dividing a
`_sum` by it gives the mean per conjunction.

- `surch_dbg_msm_cheap_df` / `surch_dbg_msm_expensive_df` are the dictionary
  df the fold costed for the first and last clause of its order — the price
  the order is built on, never a postings read.
- `surch_dbg_msm_cheap_ids` is what the cheapest clause left in play; zero
  means the intersection emptied and the later clauses were not resolved at
  all.
- `surch_dbg_msm_probe_terms` counts the fuzzy expansion terms the clauses
  AFTER the first resolved under a `within` restriction: one term list each
  where lot 6b picks the selective regime, the same terms read whole where it
  does not. A conjunction whose cheap side is still large reports the terms
  but no probes.
- `surch_dbg_msm_blocks` counts the postings payload blocks the conjunction
  decoded. A fully probed conjunction decodes no payload and reports none, and
  an index served from RAM decodes none either — the counter measures disk
  decode work, so absence means "no payload decoded", never "zero bytes".
- A histogram of a conjunction that measured zero emits no sample at all
  (4.0's rule), and every one of these series is absent with
  `SURCH_PHASE_METRICS` off.

### 4.4 Nesting — never sum a child into its parent

Some phases run inside others. They are counted in their own series, and a
parent's series already contains the child's time; summing them double-counts.

- `surch_dbg_generic_recall_us` **contains** `surch_dbg_postings_decode_us`,
  `surch_dbg_postings_validate_us`, the fuzzy step series, the term and
  postings counters, `surch_dbg_recall_candidates`, the `surch_dbg_msm_*`
  conjunction series (they measure clauses the resolver folded between its
  own start and end) and, when the resolver restricts a candidate set,
  `surch_dbg_candidates_before` / `surch_dbg_candidates_after`.
- `surch_dbg_source_verify_us` **contains** its reads
  (`surch_dbg_source_verify_reads`). Source verification is *not* part of
  hydration: it reads `_source` to decide membership, hydration reads it to
  build hits.
- `surch_dbg_hydration_us` contains the `_source` reads of the window; no
  finer series is recorded inside it.
- For `path="topk_field_sort"`, `surch_dbg_selection_us` (the window pick)
  runs inside the legacy `surch_dbg_fsort_keys_us` region, so it is nested in
  it. In `topk_keyword_sort` and `topk_exact_bool`, scoring, sort keys and
  selection are consecutive siblings, none containing another.

`surch_dbg_temp_bytes` is a lower bound, not a total: it is the peak of the
largest temporary buffer observed at one of four sites — the candidate id
vector, the term-scan bitset, the fuzzy accumulation (the appended union — one
id vector of the token's postings, reserved once — the dense accumulation
bitmaps when that regime runs — at most two of them alive at a time,
`max_doc / 4` bytes for the pair, and only above the dense threshold), or the
id vector materialised from the final bitmap), and the keyword-sort window.
Buffers owned by other
crates (postings block decode, `_source` payloads) are not counted.

### 4.5 Legacy phase series kept as-is

`fsort_*` and `general_*` predate the `path` label and remain the field-sort
and general paths' own series; where they overlap the labelled ones, the
labelled sample is the same region measured under the path:

- `surch_dbg_fsort_candidates_us` contains `surch_dbg_generic_recall_us`;
  `surch_dbg_fsort_score_us` is `surch_dbg_scoring_us{path="topk_field_sort"}`;
  `surch_dbg_fsort_keys_us` contains `surch_dbg_selection_us`;
  `surch_dbg_fsort_window_us` contains `surch_dbg_hydration_us`, and does
  not contain the `track_scores` page scoring of a `Returned` request (that
  is the `scoring` phase's sample, subtracted here so one measurement is not
  recorded twice).
- `surch_dbg_general_path_total`, `surch_dbg_general_match_us`,
  `surch_dbg_general_matched` are the general path's own figures.
- `surch_dbg_generic_ids`, `surch_dbg_generic_score_us`,
  `surch_dbg_fsort_matched`, `surch_score_ctx_load_us`,
  `surch_fuzzy_expand_us`, `surch_postings_decoded`, `surch_blocks_decoded`
  keep their old names, units and unconditional recording; panels built on
  them keep working.

### 4.6 Overhead

The recorder is installed at startup regardless, but the attribution is
**off** unless `SURCH_PHASE_METRICS=1`, so production pays for none of it.

Switch OFF (default), per request:

- one thread-local flag read per phase boundary and per instrumented call
  site, which short-circuits before the clock: no `Instant::now()` in
  `PhaseTimer`, `RecallTimer`, `FuzzyStepTimer` or in `surch-index`'s decode
  and validate paths — nothing per posting, nothing per document;
- no accumulator is created, so there is no thread-local `Phases` write, no
  per-search histogram publication and no heap traffic;
- in `surch-index`, a decoded payload still costs one thread-local read and
  one write — the counters and the optional timing share a single cell, so
  gating the clock adds no second lookup — and a term scan pays one flag read
  per walk, not one counter per dictionary term;
- one thread-local write plus one counter increment for
  `surch_search_path_total{path}` — the series this lot keeps because it is
  what names the path.

Switch ON, per request:

- two reads of the monotonic clock per measured phase;
- a thread-local accumulator created per search and dropped at the end (no
  heap allocation, no per-document allocation);
- at the end of the request, one atomic add per run phase on the Prometheus
  recorder;
- for postings, two clock reads per checked payload (`decode_ns`,
  `validate_ns`) and two per decoded block in `surch-index`.

Work pushed to another thread is not attributed: a search that fans out is
timed on the thread that flushes the request.

### 4.7 Span-first ranking

These metrics are collected for searches that execute a `span_first` clause,
independently of `SURCH_PHASE_METRICS`.

| Metric | Recorded for |
| --- | --- |
| `surch_span_first_requests_total{regime}` | One per search or `_msearch` item. `dict_miss_noop` means the term is absent from the dictionary under the ranking reader. `lazy_topk` means the reader found the term and the query qualified for bounded ranking. `general_fallback` covers other shapes. |
| `surch_span_first_reads_total{outcome}` | Sources read to resolve a score bound. `window_hit` counts the sources reused for hits in the returned window. `discarded` counts the sources read for candidates outside that window, including hits skipped by `from`. |
| `surch_span_first_uncertain_skipped_total` | Candidates whose score bounds differed and whose source was skipped when ranking stopped. |
| `surch_span_first_discarded_reads` | One observation per completed `lazy_topk` search with `size > 0`. |

## 5. RSS sampling (offline benches only)

`scripts/bench/rss-sample.sh` polls `pidstat` and emits a JSON envelope
under the `surch.bench.rss.v1` schema; consumed by
`crates/surch-demo::bench_report`. Not part of the live signal set.
