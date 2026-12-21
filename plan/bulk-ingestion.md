# Bulk Ingestion Concurrency Plan

- Primary track: A - perf / optimisation.
- Branch: `bulk-lot1` (branched from `main` at `f7de555`).
- Ownership: `#2 Indexer` (`surch-analysis` char filter), `#1 StorageEngine` / `#4 APIServer` (`surch-api` bulk dispatch, `state.rs`, `state_doc_values.rs`, `surch-index` flush counter).
- Design source: [docs/design/bulk-concurrency.md](../docs/design/bulk-concurrency.md).

## Finality

Unblock matchID's monthly dataprep concurrent `_bulk` workload (30 concurrent writers x 500 docs, explicit `_id`, 10 s client timeout) by removing avoidable per-batch CPU overhead, parallelising analysis outside the write lock, eliminating full `rebuild_index` on overwrites/deletes, and keeping HTTP I/O workers responsive — reaching >= ES 8.6.1 ingestion throughput at equal CPU with zero lost documents and bounded RSS.

## Scope

- Process-wide relaxed-atomic counters for `rebuild_index`, `ensure_terms_ready` materializations, flush/densify firings, and write-lock hold duration histogram.
- `surch-api` in-process `bulk_bench` binary and `surch-analysis` `char_filter_bench` micro-bench.
- Lots 1–4 as amended in [docs/design/bulk-concurrency.md](../docs/design/bulk-concurrency.md).

## Out of scope (Lot 1)

- Parallel prepare / analysis outside the write lock (Lot 2).
- Tombstone overwrites / deletes and removing `rebuild_index` from write paths (Lot 3).
- Lock redesign, per-index writer lock, NRT/refresh visibility changes, budget default changes, 429 admission control, and on-disk format changes (Lot 4).
- New heavy workspace dependencies.

## Lots

### Lot 0 — Measure first
- [x] Relaxed-atomic counters (`rebuild_index` calls/ns, `ensure_terms_ready` materializations/ns, `maybe_flush_by_budget` firings/ns, `maybe_densify_by_budget` firings/ns, write-lock hold ns + log2 histogram) exposed via `AppState::bulk_perf_counters()` (`9f842bf`).
- [x] In-process `bulk_bench` binary using `tests/matchid_compat/deces/mapping_real.json` and synthetic deces-shaped documents at 1 / 8 / 30 writers x {0%, 10%} duplicate `_id` mix (`9f842bf`).
- [x] `surch-analysis` `char_filter_bench` micro-bench comparing `captures_iter`, `find_iter`, `regex::replace_all`, and `PatternReplaceCharFilter::filter` with output and offset parity checks (`9f842bf`).
- [ ] Run env fact-check and `perf record -g` call-graph attribution on target 32-vCPU VM for `memcmp` (9.2%) and any `/_surch/stats` polling during dataprep.

### Lot 1 — Fresh-path quick wins under the existing lock (`bulk-lot1`)
- [x] `PatternReplaceCharFilter::filter` fast path using `find_iter` when the translated replacement has no group reference (including escaped `$$` unescaped once at construction); shared `OffsetCorrection` helper; slow path unchanged (`60a7ce1`).
- [x] `InMemoryIndex::upsert_document_deferred(&Value)` and `append_prepared_to_index` consuming fields and `FieldValueKinds` extracted from the in-hand `Value` after per-doc `ensure_fields`, skipping `pread` + JSON re-parse on fresh inserts (`60a7ce1`).
- [x] Owned `BulkOperation` / `BulkItemRequest` flow end-to-end through `bulk_state_handler` / `index_bulk_state_handler` -> `bulk_response` -> `apply_bulk_operations` -> `prepare_bulk_items` -> `dispatch_bulk_request` with zero source clones (`60a7ce1`).
- [x] Per-body cache of `resolve_write_target` keyed by distinct index name inside `prepare_bulk_items` (`60a7ce1`).
- [x] Run `apply_bulk_operations` inside `tokio::task::spawn_blocking` from both stateful bulk handlers (`60a7ce1`).
- [x] Tests: `char_filter` fast/slow parity property test and escaped-`$` test, mixed bulk parity test (`fresh + update + delete + _update + dynamic new field mid-batch`), and concurrent smoke test (8 tasks x 50 bulks, exact count) (`60a7ce1`).

### Lot 2 — Parallel prepare outside the lock; short serial commit
- [ ] Split `DocumentIndex::add_documents_with_mapping_internal` into pure analysis and `merge_preanalyzed`.
- [ ] Snapshot `Arc<IndexMapping>` per target index under short `store.read()`, run extract + classify + `analyze_document` in parallel outside the write lock, and commit sequentially in body order under `store.write()`.
- [ ] Conservative whole-batch fallback for `_update`, unknown fields, missing index, or changed mapping `Arc`.
- [ ] Mapping-evolution matrix tests and 30-writer x 200-bulk + 4-searcher stress test.

### Lot 3 — Tombstone overwrites and deletes; `rebuild_index` off the write path
- [ ] Add `LiveDocsBitset::remove` and writer-owned `pending_tombstones` folded at merge/persist with no on-disk format change.
- [ ] Audit all postings-derived readers (totals, BM25 stats, `TermScoringView`, prefix postings, sub-field columns, field lengths, fuzzy unions, `doc_value_frequencies` fallback).
- [ ] Add `WriteHistory::record_overwrite` and remove `rebuild_index()` from batch/single-doc overwrite and delete paths (keep only for `set_mapping`).
- [ ] Retry/intra-batch/sealed-segment/scroll-isolation/persistence-round-trip and state-machine property tests.

### Lot 4 — Commit scaling, budget defaults, and admission (gated on Lot 2/3 measurements)
- [ ] Code defaults for `SURCH_FLUSH_BUDGET_BYTES` (256 MiB) and `SURCH_DENSIFY_BUDGET_DOCS` (500 k–1 M), with `0` still disabling.
- [ ] Off-lock seal/densify handoff or tuned budgets based on measured tail spikes.
- [ ] Per-index writer lock without changing NRT/refresh visibility semantics.
- [ ] Queueing bounded bulk admission modeled on `search_executor` (429 only past a hard bound and after verifying dataprep retry handling).

## Gates

- [x] `cargo fmt --all -- --check` passed.
- [x] `cargo clippy -p surch-api -p surch-analysis --all-targets -- -D warnings` passed.
- [x] `cargo test -p surch-analysis -j 1` passed (40 unit + 17 integration).
- [x] `cargo test -p surch-api -j 1` passed (56 suites, 878 passed, 0 failed, 6 ignored).
- [x] Lot 1 single-writer fresh throughput >= 1.5x BEFORE baseline (`16,334 -> 24,741 docs/s`, `1.51x`).
- [x] Lot 1 30-writer p99 bulk latency < 10 s (`3.01 s`).
- [ ] Lot 1 30-writer aggregate >= single-writer aggregate (`22,323` vs `24,741 docs/s` = `0.90x` on this workstation due to 30 blocking threads competing on one unfair `std::sync::RwLock` alongside rayon; addressed by Lot 2 off-lock prepare and Lot 4 FIFO admission).
- [ ] Health endpoint (`/`) p99 < 100 ms during 30-writer saturation and PikeVM absent from `perf` top-20 (not yet verified on target VM).
- [ ] Program-level 28.9 M dataprep gate: 0 dropped sub-chunks, 0 timeouts at 10 s, exact `_count`, >= ES 8.6.1 throughput at equal CPU, peak RSS <= 7.5 GiB.

## Evidence (BEFORE vs AFTER on local workstation)

Build config: `rustc 1.91.1`, `--release`, `CARGO_BUILD_JOBS=2`.

### `char_filter_bench` (`surch-analysis`, pattern `[^\p{L}\d]` -> `" "`, 12 inputs x 50,000 iters)

| Variant | BEFORE ns/op | BEFORE MiB/s | AFTER ns/op | AFTER MiB/s |
|---|---:|---:|---:|---:|
| `captures_iter (baseline ref)` | 226.3 | 85.32 | 227.6 | 84.85 |
| `find_iter (fast path ref)` | 138.9 | 138.99 | 154.6 | 124.93 |
| `regex::replace_all (no offsets)` | 134.7 | 143.33 | 157.4 | 122.69 |
| `PatternReplaceCharFilter::filter` | 187.8 | 102.85 | 127.4 | 151.58 |

`PatternReplaceCharFilter::filter` improved **1.47x** vs BEFORE (`187.8 -> 127.4 ns/op`) and **1.79x** vs `captures_iter` reference.

### `bulk_bench` (`surch-api`, `mapping_real.json`, batch size 500, `--docs 100000 --dup-docs 10000`)

BEFORE (`9f842bf`):

| writers | dup% | count | docs/s | p50 ms | p95 ms | p99 ms | rebld | rebld ms | tmat | flsh | dnsf | lkp50 ms | lkp95 ms | lkmax ms |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 0% | 100000 | 16334 | 30.40 | 39.90 | 43.95 | 0 | 0.0 | 0 | 0 | 0 | 33.55 | 33.55 | 37.80 |
| 8 | 0% | 100000 | 20765 | 72.88 | 93.87 | 103.95 | 0 | 0.0 | 0 | 0 | 0 | 33.55 | 33.55 | 34.96 |
| 30 | 0% | 100000 | 23169 | 64.75 | 82.05 | 95.65 | 0 | 0.0 | 0 | 0 | 0 | 27.71 | 27.71 | 27.71 |
| 1 | 10% | 9123 | 2976 | 181.08 | 298.88 | 306.75 | 19 | 3185.5 | 0 | 0 | 0 | 268.44 | 298.97 | 298.97 |
| 8 | 10% | 9123 | 2961 | 496.85 | 926.78 | 989.26 | 20 | 3289.6 | 0 | 0 | 0 | 268.44 | 349.98 | 349.98 |
| 30 | 10% | 9123 | 3101 | 459.45 | 788.56 | 839.27 | 19 | 3128.4 | 0 | 0 | 0 | 268.44 | 296.31 | 296.31 |

AFTER (`60a7ce1`):

| writers | dup% | count | docs/s | p50 ms | p95 ms | p99 ms | rebld | rebld ms | tmat | flsh | dnsf | lkp50 ms | lkp95 ms | lkmax ms |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 0% | 100000 | 24741 | 20.55 | 28.60 | 31.42 | 0 | 0.0 | 0 | 0 | 0 | 33.35 | 33.35 | 33.35 |
| 8 | 0% | 100000 | 26941 | 121.73 | 284.22 | 595.57 | 0 | 0.0 | 0 | 0 | 0 | 30.75 | 30.75 | 30.75 |
| 30 | 0% | 100000 | 22323 | 433.19 | 1823.14 | 3010.65 | 0 | 0.0 | 0 | 0 | 0 | 33.55 | 33.55 | 39.63 |
| 1 | 10% | 9123 | 3529 | 143.14 | 233.72 | 251.93 | 19 | 2731.0 | 0 | 0 | 0 | 249.30 | 249.30 | 249.30 |
| 8 | 10% | 9123 | 3595 | 601.69 | 2447.77 | 2763.13 | 20 | 2703.8 | 0 | 0 | 0 | 262.31 | 262.31 | 262.31 |
| 30 | 10% | 9123 | 3698 | 890.03 | 2460.62 | 2702.18 | 20 | 2652.4 | 0 | 0 | 0 | 241.84 | 241.84 | 241.84 |

Notes:
- `lkp50`/`lkp95` are log2-bucket upper bounds (clamped at `lkmax`).
- In the 10% dup mix, ~80–90% of wall time is spent in `rebuild_index` (19–20 rebuilds on 10k docs = 2.65–3.29 s), which Lot 3 addresses.
- Under `spawn_blocking`, all 30 concurrent writers enter `bulk_response` at once instead of being capped by Tokio worker count, increasing observed `RwLock` queueing tail (still < 10 s) while keeping Tokio I/O workers free.

## Merge status

- Pending review and merge from branch `bulk-lot1` to `main` (not pushed).
