# Bulk Ingestion Concurrency Plan

- Primary track: A - perf / optimisation.
- Branches: `bulk-lot1`, `bulk-lot-b`, `bulk-lot-c`, `budget-defaults`,
  `ingest-m2-fix-opus`, `ingest-m4-opus` (M3-M4), `ingest-m5-opus` and
  `ingest-m6-opus` — all merged to `main` (see Merge status below).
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

### Lot 2 (Lot C) — Parallel prepare outside the lock; short serial commit (`bulk-lot-c`)
- [x] Split `DocumentIndex::add_documents_with_mapping_internal` into pure `pub fn analyze_document(fields, mapping) -> Result<AnalyzedDocument>` (no `doc_id` yet, rejects empty field name) and `pub fn merge_preanalyzed(&mut self, doc_id, AnalyzedDocument) -> Result<()>` (duplicate check + `terms_dirty = true` at commit).
- [x] Snapshot `Arc<IndexMapping>` per target index under short `store.read()`, run extract + `OwnedKindTracker::classify_bits` + `analyze_document` + `serde_json::to_vec` in parallel on rayon outside the write lock, and commit in body order under `store.write()` (`upsert_document_deferred_serialized`, Lot B tombstones/appends/intra-batch dedup, `value_kinds` merged for all batch writes including intra-batch superseded docs to match fallback, budgets checked once per batch).
- [x] Conservative whole-batch in-lock fallback (`apply_document_write_batch_in_lock`) for `_update`, unknown field (fast pre-check before rayon), missing index, analysis error, or live mapping `Arc` pointer inequality under `store.write()`.
- [x] Unit + integration tests: `analyze_document_and_merge_preanalyzed_match_and_guard_errors`, `bulk_lot_c_mapping_change_hook_forces_fallback_and_reanalyzes` (`#[cfg(test)] before_bulk_commit` hook), `bulk_lot_c_paths_dispatch_expected_fast_and_fallback_routes`, `tests/bulk_lot_c.rs` (mapping-evolution at doc 0/250, concurrent dynamic-field batches, `_update` fallback parity, and 30-writer x 200-bulk + 4-searcher stress with exact `_count` and sampled GET sweep).

### Lot 3 (Lot B) — Tombstone overwrites and deletes; `rebuild_index` off the write path (`bulk-lot-b`)
- [x] Symmetric `WriteHistory::record_overwrite(id, old, new)` releasing `old`'s insert step and counting `new` under the current offset, plus brute-force oracle + framed encode/decode round-trip property test (`9df2840`).
- [x] Mint-new overwrites in `upsert_document_deferred` and upsert+delete streaming join in `merge_forward_fst` with slot zeroing (scroll-shared chunks forked via `Arc::make_mut`) and zeroed-slot guards in both `DenseIdMaps::uid` (heap) and `IdMapRegions::{has_uid, to_heap}` (disk), plus `densify` vs `densify_full` equivalence oracle test (`9df2840`).
- [x] `LiveDocsBitset::remove`, `pending_tombstones` overlay (never `Arc::make_mut` a sealed/shared/persisted segment), `has_tombstones` fast-path latch, choke-point filtering across cursors, `decode_from_segment(_checked)`, `visit_term_doc_ids_checked`, `term_doc_ids(_checked)`, `probe_term_doc_ids`, `term_prefix_doc_ids/set`, `prefix_postings(_checked/_count)` (raw count preserved for persist), `TermFrequencyCursor`, `doc_ids`/`live_docs`/`live_doc_count`, and `index_covers_live_documents`/`doc_value_frequencies` gated on `!has_tombstones` (`d61edbf`).
- [x] Tombstone-filtered `merge_term_dictionaries_filtered` returning per-field surviving `(total_terms, distinct_docs)` stats, atomic cascade-level clearing of `pending_tombstones`, and `merge_field_stats` recompute (norms `doc_count`/`min_doc_len` from live non-zero bytes, `total_terms` from surviving postings; no-norms `doc_count` from distinct live postings); empty-keyword merge-stats epsilon pinned by unit test (`6ef82bf`).
- [x] `fold_pending_tombstones` + `persist_segments_dirty` bypassing `SegmentPersistCache` on folded segments (no on-disk format change) with cached-segment fold + reopen test (`b3a5094`).
- [x] Removed `needs_full_rebuild` from batch writes, flipped single-doc `upsert_document`/`delete_document` and `apply_document_write_batch` to tombstone + append with intra-batch dedup skipping tokenization of superseded docs, fixed `single_term_match_topk_streamed` raw `global_df()` total, `search_score_main.rs` raw `doc_freq` (matching B10 + scoring cursor), and `live_doc_ids()` densified-hole filtering; added `tests/bulk_tombstones.rs` covering version/seq ladder, intra-batch `[alpha, beta, delete, gamma]`, active/sealed-RAM/sealed-disk (`*_DISK=1` + tiny overrides + reopen)/merged docs, scroll isolation, logical v1 + physical v2 snapshots, and deterministic `BTreeMap` oracle state machine (`48d171f`).
- [x] Added `--dup-permille`, exact in-bench `_count` assertion, contiguous `written_ids`, and pre/post-refresh retry-vs-fresh p50 probe to `bulk_bench` (`bulk-lot-b`).

**Downgrade safety (Lot B review P1-2):** a data dir written by a Lot-B
binary must NEVER be opened by an older (pre-Lot-B) binary. Tombstones ride
`.seg` live bits + zeroed id slots + raw prefix side tables; a pre-Lot-B
binary has no slot guard in `DenseIdMaps::uid` and no postings/prefix
filtering, so it serves ghosts and double-visible `_id`s — even after a full
merge (raw prefix side tables and stale reverse spans survive merges). The
only downgrade path is a logical snapshot / re-ingest into a fresh index.
See `docs/ops/persistence.md` ("Downgrade safety").

### Lot 4 — Commit scaling, budget defaults, and admission (gated on Lot 2/3 measurements)
- [x] Code defaults for `SURCH_FLUSH_BUDGET_BYTES` (256 MiB) and `SURCH_DENSIFY_BUDGET_DOCS` (500 k–1 M), with `0` still disabling.
- [x] Off-lock seal/densify handoff or tuned budgets based on measured tail spikes. The handoff itself came with M3 (seal lane) and M4 (fold and merge lanes): seal, fold and merge build with no lock. This item removes what still grew with the generation under the sequencer (branch `lot/l69-offlock-seal-densify`):
  - The next generation is given room for as many ids as the one just closed, and an eighth more. Its id maps used to grow from nothing, each growth moving every entry under the sequencer. The first generation after the writer starts still grows.
  - The tombstones are sorted by the seal, off every lock, no longer by the rotation; the install under the store lock no longer filters them.
  - The rotation is counted in the sequencer holds; it was not measured before.
  - Budgets unchanged: the seal and the fold hold no lock, so a smaller budget would not shorten a hold, and no measurement supports another value.
  - Measured on the loaded workstation, trends only. Before, release binary of M6, G2 at 50 % updates, 500 000 ids, 900 000 operations, 4 writers: 3 publishes, store-lock hold 3.5 ms at most; sequencer p99 1.2 ms but max 489 ms. Before and after, debug build, one writer, 300 000 overwrites per generation, median of 10: longest sequencer hold of a chunk 62 to 9 ms, rotation 107 to 0.11 ms.
- [ ] VM: sequencer max and p99, publish hold and peak RSS of the item above, before and after, on `bulk_bench --mode throughput` and `--mode g2 --scale smoke --id-set 1000000 --docs 1500000` (the G2 default triggers no publish).
- [ ] Per-index writer lock without changing NRT/refresh visibility semantics.
- [x] Queueing bounded bulk admission modeled on `search_executor` (429 only past a hard bound and after verifying dataprep retry handling). Branch `lot/l71-bounded-admission`, not merged.
  - `crates/surch-api/src/bulk_executor.rs`: `SURCH_BULK_THREADS` slots (available cores), FIFO queue bounded by `SURCH_BULK_QUEUE_CAPACITY` (10,000) and `SURCH_BULK_QUEUE_BYTES` (256 MiB), `surch_bulk_*` metrics.
  - Dataprep retry handling verified in its source (claim 13 of the design): an HTTP 429 loses the sub-chunk, item 429s are retried. A rejection is therefore a 200 whose items are all 429 `es_rejected_execution_exception`, and writes nothing.
- [ ] Measure bounded bulk admission on the target VM: throughput and p99 at 1 / 8 / 30 writers against `main`, 0 rejections and 0 lost sub-chunks in the dataprep shape.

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

### Lot B (`bulk-lot-b`) `bulk_bench` production-env gate (`--mapping dataprep --docs 1000000 --data-dir $PWD/.tmp/bench`)

Env: `SURCH_POSTINGS_DISK=1 SURCH_PREFIX_DISK=1 SURCH_IDMAP_DISK=1 SURCH_SOURCE_COMPRESS=1 SURCH_DENSIFY_BUDGET_DOCS=1000000 SURCH_FLUSH_BUDGET_BYTES=268435456 SURCH_MERGE_MAX_DOCS=7000000 SURCH_MERGE_FANIN=8`.
Scale note: run at **1 M docs** (not 2 M) to stay comfortably above the workstation's 50 GB free-disk guardrail (`57 GB` free during runs; `.tmp/bench` deleted between cells and at end).

| writers | dup% | count | docs/s | p50 ms | p95 ms | p99 ms | rebld | rbld ms | tmat | flsh | dnsf | lkp50 ms | lkp95 ms | lkmax ms | disk bytes | retry/fresh p50 |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| 1 | 0.0% | 1000000 | 10363 | 43.80 | 73.40 | 100.90 | 0 | 0.0 | 0 | 3 | 1 | 67.11 | 67.11 | 1155.80 | 412726402 | pre=0.85x (30.6/35.9ms), post=0.89x (32.1/35.9ms) |
| 1 | 1.0% | 990005 | 11762 | 40.28 | 51.87 | 59.18 | 0 | 0.0 | 0 | 3 | 1 | 67.11 | 67.11 | 1241.81 | 413611657 | pre=0.94x (31.1/33.0ms), post=1.11x (32.1/28.8ms) |
| 30 | 0.0% | 1000000 | 12845 | 1039.88 | 2088.14 | 2712.51 | 0 | 0.0 | 0 | 3 | 1 | 67.11 | 67.11 | 1360.39 | 134221134 | - |
| 30 | 1.0% | 990005 | 12893 | 1025.13 | 2084.39 | 3221.64 | 0 | 0.0 | 0 | 3 | 1 | 67.11 | 67.11 | 1339.35 | 134221134 | - |

Gate verdicts (vs `< 133 docs/s` timeout before Lot B at 1% duplicates):
- `rebuild_index_calls == 0`: PASS (0 across all 4 cells).
- `1% >= 0.9x 0% docs/s`: PASS (`1.13x` at 1 writer, `1.00x` at 30 writers).
- `30-writer aggregate >= 9k docs/s at 1%`: PASS (`12,893 docs/s`).
- `p99 < 10 s` (target `< 5 s`): PASS (`59–101 ms` at 1 writer, `2.71–3.22 s` at 30 writers).
- `retry p50 <= 1.2x fresh`: PASS (`pre=0.85x / post=0.89x` at 0%, `pre=0.94x / post=1.11x` at 1%).
- `exact count`: PASS (`1,000,000` at 0%, `990,005` at 1%, asserted in-bench).

### Lot C (`bulk-lot-c`) `bulk_bench` production-env gate (`--mapping dataprep --docs 1000000 --dup-permille 0,10`)

Primary measurement (conductor-run, owner workstation, **32 cores**, same binary commits `36a7ea8` vs `49bcf72`, prod env: `SURCH_POSTINGS_DISK=1 SURCH_PREFIX_DISK=1 SURCH_IDMAP_DISK=1 SURCH_SOURCE_COMPRESS=1 SURCH_DENSIFY_BUDGET_DOCS=1000000 SURCH_FLUSH_BUDGET_BYTES=268435456 SURCH_MERGE_MAX_DOCS=7000000 SURCH_MERGE_FANIN=8`, 1 M docs per cell, writers `1/8/30`, `--dup-permille 0,10`, source `.bench-32c.txt`):

BEFORE (`bulk-lot-b` = `36a7ea8`):

| writers | dup% | count | docs/s | p50 ms | p95 ms | p99 ms | rebld | rbld ms | tmat | flsh | dnsf | lkp50 ms | lkp95 ms | lkmax ms |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 0.0% | 1000000 | 12577 | 38.14 | 46.09 | 50.84 | 0 | 0.0 | 0 | 3 | 1 | 33.55 | 67.11 | 859.79 |
| 8 | 0.0% | 1000000 | 12902 | 272.37 | 542.18 | 1179.07 | 0 | 0.0 | 0 | 3 | 1 | 67.11 | 67.11 | 997.86 |
| 30 | 0.0% | 1000000 | 11764 | 868.65 | 3232.04 | 7217.31 | 0 | 0.0 | 0 | 3 | 1 | 67.11 | 67.11 | 1941.13 |
| 1 | 1.0% | 990005 | 12832 | 36.20 | 47.11 | 53.58 | 0 | 0.0 | 0 | 3 | 1 | 33.55 | 67.11 | 1362.54 |
| 8 | 1.0% | 990005 | 12182 | 295.07 | 602.37 | 983.23 | 0 | 0.0 | 0 | 3 | 1 | 67.11 | 67.11 | 1238.19 |
| 30 | 1.0% | 990005 | 11726 | 1023.35 | 2731.26 | 5199.95 | 0 | 0.0 | 0 | 3 | 1 | 67.11 | 67.11 | 2566.48 |

AFTER (`bulk-lot-c` = `49bcf72`):

| writers | dup% | count | docs/s | p50 ms | p95 ms | p99 ms | rebld | rbld ms | tmat | flsh | dnsf | lkp50 ms | lkp95 ms | lkmax ms |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 0.0% | 1000000 | 17123 | 25.66 | 34.62 | 84.41 | 0 | 0.0 | 0 | 3 | 1 | 16.78 | 33.55 | 900.17 |
| 8 | 0.0% | 1000000 | 16858 | 207.45 | 458.12 | 1138.53 | 0 | 0.0 | 0 | 3 | 1 | 33.55 | 33.55 | 1332.37 |
| 30 | 0.0% | 1000000 | 16092 | 850.70 | 1729.62 | 2661.48 | 0 | 0.0 | 0 | 3 | 1 | 33.55 | 33.55 | 1801.22 |
| 1 | 1.0% | 990005 | 12229 | 30.51 | 38.96 | 413.58 | 0 | 0.0 | 0 | 3 | 1 | 33.55 | 33.55 | 1899.48 |
| 8 | 1.0% | 990005 | 14170 | 228.36 | 643.05 | 1657.62 | 0 | 0.0 | 0 | 3 | 1 | 33.55 | 67.11 | 2891.91 |
| 30 | 1.0% | 990005 | 15323 | 861.98 | 2223.18 | 2942.30 | 0 | 0.0 | 0 | 3 | 1 | 33.55 | 33.55 | 1745.11 |

`/usr/bin/time -v`, whole 6-cell run (32 cores):
- Lot B (`36a7ea8`): `user 988.87 s, sys 2400.42 s` (`3389.29 CPU-s`), `686% CPU`, `wall 8:13.70`, `peak RSS 3267588 KiB`.
- Lot C (`49bcf72`): `user 928.41 s, sys 66.65 s` (`995.06 CPU-s`), `238% CPU`, `wall 6:57.16`, `peak RSS 3664580 KiB`.

Lot C gate verdicts (32-core owner workstation):
- `rebuild_index_calls == 0` and exact `_count`: PASS (0 rebuilds, `1,000,000` / `990,005` across all 6 cells).
- `p99 < 5 s` at 30w/1%: PASS (`5,199.95 ms -> 2,942.30 ms`, `5.2 s -> 2.9 s`; `lkp95` halved `67.11 -> 33.55 ms`).
- `CPU-s`: PASS (whole 6-cell run `3,389 -> 995 CPU-s`; Lot B burnt `2,400 s` of system time in lock contention vs `66.65 s` in Lot C).
- `throughput` at 30w/1% (target `>= 2x` Lot B): NOT MET (`11,726 -> 15,323 docs/s`, **1.31x**, NOT the 2x target).
- `peak RSS <= Lot B x 1.10`: MARGINAL (`3,267,588 -> 3,664,580 KiB`, **1.12x** vs `1.10`).
- `lkp50 >= 5x lower`: NOT MET (`67.11 -> 33.55 ms` log2 bucket at 30w/1%). **Serial `merge_preanalyzed` (~81% of commit hold, `12.24 ms / 500 docs` in the phase-split probe below) scopes Lot D1** (sorted-run pre-aggregation outside the lock + linear merge into `PostingsBuilder`, plus `prefix_postings` BTree contention).

#### Secondary note: 3-vCPU sandbox run & phase-split probe

Host: workstation `nproc=3` (3 vCPU; `systemd-run --user --scope` unavailable in sandbox, all other build guardrails kept). Scale: 1 M docs per cell, one process per cell wrapped in `/usr/bin/time -v`, `.tmp/bench` deleted between cells and at end.

BEFORE (`bulk-lot-b` = `36a7ea8`, 3 vCPU):

| writers | dup% | count | docs/s | p50 ms | p95 ms | p99 ms | flsh | dnsf | lkp50 ms | lkp95 ms | lkmax ms | user s | sys s | CPU-s/1M | wall s | CPU% (of 3 vCPU) | vol ctx | peak RSS KiB |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 0.0% | 1000000 | 13899 | 34.58 | 43.11 | 48.99 | 3 | 1 | 33.55 | 67.11 | 869.94 | 99.27 | 1.26 | 100.53 | 73.84 | 136% (1.36/3) | 133435 | 1480468 |
| 8 | 0.0% | 1000000 | 16251 | 206.48 | 501.62 | 896.40 | 3 | 1 | 33.55 | 67.11 | 1060.55 | 91.53 | 3.65 | 95.18 | 62.60 | 152% (1.52/3) | 1787436 | 1629912 |
| 30 | 0.0% | 1000000 | 17788 | 442.44 | 3051.57 | 7124.16 | 3 | 1 | 33.55 | 67.11 | 944.76 | 84.32 | 3.61 | 87.93 | 57.27 | 153% (1.53/3) | 1669874 | 1873072 |
| 1 | 1.0% | 990005 | 18970 | 24.09 | 35.18 | 41.57 | 3 | 1 | 33.55 | 33.55 | 933.38 | 72.45 | 1.01 | 73.46 | 54.31 | 135% (1.35/3) | 107708 | 1459584 |
| 8 | 1.0% | 990005 | 18565 | 178.57 | 441.14 | 997.44 | 3 | 1 | 33.55 | 33.55 | 935.94 | 80.08 | 2.93 | 83.01 | 54.80 | 151% (1.51/3) | 1673738 | 1594120 |
| 30 | 1.0% | 990005 | 18174 | 549.98 | 2268.35 | 5788.64 | 3 | 1 | 33.55 | 67.11 | 1027.93 | 82.09 | 3.35 | 85.44 | 56.03 | 152% (1.52/3) | 1682819 | 1843988 |

AFTER (`bulk-lot-c`, 3 vCPU):

| writers | dup% | count | docs/s | p50 ms | p95 ms | p99 ms | flsh | dnsf | lkp50 ms | lkp95 ms | lkmax ms | user s | sys s | CPU-s/1M | wall s | CPU% (of 3 vCPU) | vol ctx | peak RSS KiB |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 0.0% | 1000000 | 14401 | 31.31 | 39.86 | 83.93 | 3 | 1 | 33.55 | 33.55 | 1134.46 | 93.87 | 1.25 | 95.12 | 80.00 | 118% (1.18/3) | 20581 | 1462732 |
| 8 | 0.0% | 1000000 | 13808 | 266.14 | 541.28 | 885.70 | 3 | 1 | 33.55 | 67.11 | 754.43 | 110.62 | 6.99 | 117.61 | 73.77 | 159% (1.59/3) | 3416055 | 1726444 |
| 30 | 0.0% | 1000000 | 16007 | 877.95 | 1573.37 | 2439.91 | 3 | 1 | 33.55 | 33.55 | 1335.06 | 93.76 | 8.44 | 102.20 | 65.90 | 155% (1.55/3) | 4123549 | 2104200 |
| 1 | 1.0% | 990005 | 16491 | 28.88 | 36.09 | 52.42 | 3 | 1 | 16.78 | 33.55 | 638.79 | 88.06 | 0.90 | 88.96 | 62.51 | 142% (1.42/3) | 20514 | 1458776 |
| 8 | 1.0% | 990005 | 16854 | 231.55 | 369.19 | 773.16 | 3 | 1 | 33.55 | 33.55 | 719.99 | 92.68 | 6.28 | 98.96 | 60.30 | 164% (1.64/3) | 3734901 | 1685080 |
| 30 | 1.0% | 990005 | 18208 | 793.51 | 1348.82 | 1745.29 | 3 | 1 | 33.55 | 33.55 | 902.60 | 85.85 | 7.45 | 93.30 | 55.91 | 166% (1.66/3) | 4089731 | 2048588 |

200 k-doc phase-split probe (temporary instrumentation, reverted before commit; `dup=1.0%`, `flsh=0`, `dnsf=0`):
- `w=1`: `mean_prep_ms = 7.40`, `mean_commit_ms = 15.10`, `mean_merge_plus_budgets_ms = 12.24` (81% of commit lock hold).
- `w=30`: `mean_prep_ms = 172.47` (30 writers queueing on 3 rayon threads), `mean_commit_ms = 20.31`, `mean_merge_plus_budgets_ms = 12.24`.

### Lot D0 (`budget-defaults`) — code defaults for the flush/densify budgets (`9021a81`)

- [x] `flush_budget_bytes()` defaults to `268435456` (256 MiB) and `densify_budget_docs()` to `1000000` when their env vars are unset (pure helpers `flush_budget_bytes_from` / `densify_budget_docs_from`; unparseable also yields the default). Explicit `0` still disables either budget; per-index overrides unchanged. Unit tests cover unset / `0` / explicit for both. Mono-segment tests switched to the per-index overrides (`set_flush_budget_bytes_override(None)`): `range_ordinal_tests::an_unreadable_spilled_dictionary_is_a_read_error_not_a_refusal`, ignored `scroll_memory::search_timing_at_scroll_segment_limit`.
- [x] Full workspace suite green (`1565 passed, 0 failed`), `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings` clean.
- [x] `bulk_bench --mapping dataprep --docs 1000000 --writers 1,30 --dup-permille 10 --data-dir $PWD/.tmp/bench-*` under the explicit production env (`SURCH_POSTINGS_DISK=1 SURCH_PREFIX_DISK=1 SURCH_IDMAP_DISK=1 SURCH_SOURCE_COMPRESS=1 SURCH_DENSIFY_BUDGET_DOCS=1000000 SURCH_FLUSH_BUDGET_BYTES=268435456 SURCH_MERGE_MAX_DOCS=7000000 SURCH_MERGE_FANIN=8`), A/B/A/B on this 3-vCPU workstation vs base `fb57fcd`: BEFORE w1 `8301`/`12918` docs/s, w30 `12668`/`14934`; AFTER w1 `13884`/`8393`, w30 `14567`/`10505`. Run-to-run noise (±40% at w1) dominates; means within ~5–9%, and every run shows exact `_count` (`990005`), `rebld=0`, `flsh=3`, `dnsf=1`, byte-identical on-disk sizes (`413611657` / `134221134`). No regression.

## Merge status

- `bulk-lot-b` (based on `bulk-lot1` at `f98b38d`): merged into `main` (`25bf57c`).
- `bulk-lot-c` (based on `bulk-lot-b` at `36a7ea8`): merged into `main` (`fb57fcd`).
- `ingest-m0-spike` (based on `main` at `fb57fcd`): M0 spike and baseline harnesses (merged in PR #75).
- `ingest-m1` (based on `ingest-m0-spike` at `254f226`): M1 pure foundations complete, unwired, zero behaviour change (merged in PR #75).

**Merged program status (2026-12-22).** Lots A/B/C/D0 merged in PR #71
(`7cb2ce0`), #72 (`25bf57c`), #73 (`fb57fcd`) and #74 (`1e8eb55`). M0-M6
merged on 2026-12-22: M0-M2 in PR #75
(`f5e3b62453d424c3d0b5a72a01610a72002c822f`), M3-M4 in PR #76
(`70717d4f1d0d3e1b91da98c6d1346fd8536f6144`), M5 in PR #77
(`02e0a3c0a9318bb59becd2081b12d4e684820ddb`) and M6 in PR #78
(`2cd74e6cbb60058429d4e1864cbcdf465346b7bc`). Evidence: `ci` run
`51167844660` and `docker-build` run `51167844703` success on
`2cd74e6`, publishing `ghcr.io/rhanka/surch:sha-2cd74e6cbb60058429d4e1864cbcdf465346b7bc`
and `bench-sha-2cd74e6cbb60058429d4e1864cbcdf465346b7bc` (of the
intermediate merges, only PR #76's `ci` run `51167513029` and PR #77's
`51167684323` were cancelled, by design — `cancel-in-progress` per
ref in `ci.yml`, not failures; PR #75's run `51098903585` and PR
#78's `51167844660` succeeded); independent delta review GO for
PR #76/#77/#78 (`.remote/m76-78-delta-review.md`); prior reviews GO
on code correctness for M4 (`.remote/m4-rereview.md`), M5
(`.remote/m5-rereview.md`) and M6 (`.remote/m6-files-review.md`),
while the M3 re-review (`.remote/m3-rereview.md`) passed the code
but returned NO-GO on unrun and unwaived performance gates — the
merge was the owner's decision; owner GO on 2026-12-22 at 15:53 EST
covers PR #76, #77 and #78 only (conductor session; PR #75 had
merged at 10:41 EST after the separate 10:40 EST answer).

**Owner-accepted open gates.** Two owner answers frame the merges:
at 10:40 EST, PR #75 only (conductor handover; PR #75 merged at
10:41 EST), and at 15:53 EST, PR #76, #77 and #78 (decision record
in `.track/events.jsonl`). The 15:53 answer accepted merging those
three PRs with the following gates still open; none of them is
marked met by the merge (for PR #75, the 10:40 answer accepted the
M0-M2 criteria then on record: memory +3-18% at 1 M docs pending
the jemalloc VM rerun, and the 0.4-0.6 s/segment lock hold recorded
at M2, fixed in M3-M4 by the background seal/merge/fold lanes):

- [ ] Sequencer p99 <= 8 ms (VM): NOT MET (M3 checklist: 8.4-9.4 ms at
  1 M docs, 33.6 ms on 100% partial updates before M6; M6 later
  measured 1.8 ms at 50% partial updates and 0.9 ms at 100%). VM
  rerun on the final binary decides.
- [ ] 80 000 docs/s sustained at 29.4 M docs: NOT MET (M6 VM: 77 718
  docs/s over HTTP, 0 lost). VM rerun decides.
- [ ] Peak RSS vs Lot C / jemalloc: NOT MET / unmeasured (glibc
  figures in the M2 checklist below; server jemalloc peak not
  measured). VM rerun decides.

Still open, with no acceptance recorded:

- [ ] M5 `_refresh` gate: after 10 M docs in 3 s or less — 2.65 to
  3.15 s measured (see the M6 gates below).
- [ ] G4 memory per idle index within 64 KiB of Lot C: not met once
  idle (met right after the load; see the M6 gates below).
- [ ] Production replay on real matchID data (M7): open, as a
  separate condition — nothing is proven on real data yet; the
  2026-12-22 monthly-run attempts failed before Surch started (see
  Track D in [PLAN.md](../PLAN.md)). No paid attempt before the
  free rehearsal (postponed to 2026-12-23 after 11:00 EST).

## Concurrent writers (M0–M7)

Design authority: `.design-review.md` (merged design = `.design-fable.md` skeleton with 6 amendments). Field facts: `.design-facts.md` (PRO2-L, 32 vCPU, Lot C sustains 6.8 k docs/s mean over 26 M docs using ~2/32 cores, 715 retried batches, 292 lost sub-chunks at 10 s timeout; ES 8.6.1 sustains 42.5 k docs/s with 0 loss).

### Lot roadmap

- **M0** — Spike and baselines (hard go/no-go). **Merged in PR #75 (`f5e3b62453d424c3d0b5a72a01610a72002c822f`).**
- **M1** — Pure foundations (`WriteHistory` `decide`/`record_*_at`, `seal_generation`, `IdLayer`/`dead` bitset, unwired). **Merged in PR #75 (`f5e3b62453d424c3d0b5a72a01610a72002c822f`).**
- **M2** — Generations under existing lock (serial structural switch + 256 MiB flush / 1 M densify code defaults). **Merged in PR #75 (`f5e3b62453d424c3d0b5a72a01610a72002c822f`), with its two NOT MET gates accepted by the owner (see Owner-accepted open gates above).**
- **M3** — Concurrent writers + background seal lane (per-index `IndexWriter`, LIFO slots, `SourceStore` `RwLock`, writer-assisted sealing, chunked oversized bulks). **Merged in PR #76 (`70717d4f1d0d3e1b91da98c6d1346fd8536f6144`).**
- **M4** — Background merge and densify lanes (+ **M4b** layered forward FST if M0/S5 exceeds 8 s at 29 M). **Merged in PR #76 (`70717d4f1d0d3e1b91da98c6d1346fd8536f6144`).**
- **M5** — Opt-in `index.refresh_interval` semantics (unset keeps read-triggered visibility). **Merged in PR #77 (`02e0a3c0a9318bb59becd2081b12d4e684820ddb`).**
- **M6** — Generic write paths (optimistic `_update`, process-wide buffer budget, idle-writer housekeeping). **Merged in PR #78 (`2cd74e6cbb60058429d4e1864cbcdf465346b7bc`).**
- **M7** — PRO2-L 29.4 M acceptance + G1–G6 matrix + ES-oracle parity. **Open: the NOT MET VM gates and the real-data production replay remain (see Owner-accepted open gates above).**

### M0 checklist

- [x] Minimal `#[doc(hidden)]` spike visibility hooks (`PostingsBuilder::term_count`, `PostingsBuilder::merge_and_build_for_spike`, `document_index::spike_hooks`, `state::spike_hooks`) with zero production behaviour change. Removed with the spike binary.
- [x] `bulk_bench` generic modes G1–G6 (`--mode g1|g2|g3|g4|g5|g6|all`) preserving default `--mode throughput`.
- [x] `bulk_bench` real-HTTP client-timeout harness (`--mode http-timeout`, loopback axum server, configurable `--timeout-ms 10000` and `--max-tries 3`, retry/drop accounting, refresh + exact `_count` check on 0 loss).
- [x] Throwaway spike binary `crates/surch-api/src/bin/ingest_spike.rs` implementing S1–S6 with `--scale smoke|full`, JSONL output (`name`, `params`, `docs_per_s`, `us_per_doc`, `wall_s`, `cpu_s`, `peak_rss_kib`), compact in-memory key generators (zero disk preload for 29 M ids). Removed before the merge to `main`; commit `254f226` holds it.
- [x] Dataprep `_count` / `_refresh` finding recorded (from `.design-facts.md` addendum, verified in matchID code):
  - The dataprep never calls `_count`, `_refresh`, or `_flush` during ingestion — only `_bulk` (op `index`, explicit `_id`) plus index delete/create at start; mapping sets `refresh_interval: 30s`.
  - The bench produces the final `_count` after the recipe ends by calling `POST /deces/_refresh` (Lot C: 61.7 s, Lot B: 54.7 s vs a few seconds on ES), then `GET _count`, then `_flush` before snapshot. During ingestion it probes `_count` without refresh at most once per 60 s.
  - M5 input: exact `_count` after explicit `_refresh`; without refresh, ~30 s lag is acceptable; explicit `_refresh` taking ~60 s is itself a defect to fix (target: a few seconds).
- [x] Smoke-scale verification of S1–S6, G1–G6, and `http-timeout` on the local 3-core host (numbers below are smoke only, NOT gates).
- [ ] Run full-scale M0 matrix on the 32-core host and record Lot C baselines for every row (commands below).
- [ ] Evaluate M0 go/no-go gates:
  - S6 >= 51 k docs/s at 30 writers and CPU/doc within 1.10x of Lot C.
  - S1 <= 8 us/doc at 29 M ids and 30 threads (decides whether FST pre-resolution is required in M3).
  - S3 and S4 each >= 80 k docs/s-equivalent on one lane.
  - S5 `merge_forward_fst` rebuild <= 8 s at 29 M hash and UUID ids (if FAIL, M4b layered forward FST becomes mandatory before M3 acceptance).

### M1 checklist (`ingest-m1` — pure foundations, unwired, zero production behaviour change)

- [x] `WriteHistory` split in `crates/surch-api/src/state_write_history.rs`: read-only `HistoryView` trait, pure `decide_upsert` / `decide_overwrite` / `decide_delete` (with `u32::MAX` saturation), time-explicit `record_upsert_at` / `record_overwrite_at` / `record_delete_at` (recomputing via `decide_*`), and `HistoryOp` / `replay_op`; existing `record_*` methods delegate directly with `now_ms()`.
- [x] New unwired module `crates/surch-index/src/document_index/generation.rs` (+ `PostingsBuilder::merge_from`): per-batch `ColumnBlock`, writer-private `SlotBuilder`, pure `seal_generation` (K-way postings union + `doc_base`-sorted block concatenation + intra-generation tombstones + pinned `disk_enabled` and `p2_integrity_max_bytes`), explicit `TombstoneMode::{Inferred, Published}` (`tombstone_docs_mode`), and `DocumentIndex::install_sealed_segment` (O(1) `Arc` install + `has_tombstones` latch).
- [x] New unwired library `crates/surch-api/src/state_id_layers.rs`: `IdEntry::{Live, Deleted { version, expires_at }}`, `IdLayer`, `IdLayerBuilder`, `DeadBits`, `DenseForward` trait (implemented for `DenseIdMaps` and `LayeredDenseIdMaps`), `LayeredIdMap` (newest-first `_id` lookup + `O(log L)` `doc_end` binary search), and M4b tiered forward-FST building blocks (`ForwardFstTier`, `LayeredDenseIdMaps`, `O(folded log folded)` `fold_layers_into_tier`, streaming `compact_forward_tiers`, and COW `zero_dead_slots`).
- [x] Tests (hand-rolled seeded splitmix64 RNG, zero new dependencies):
  - **T-hist** (`state::write_history::tests::t_hist_*`): lagged published `WriteHistory` + multi-generation `SequencerHistoryView` vs monolithic `record_*` (equal revisions, byte-identical framed `WriteHistory::encode` payloads at every publish cut, `WriteHistory::decode` round-trip, `existed=true` and `u32::MAX` saturation).
  - **T-seal** (`document_index::generation::tests::t_seal_*`, `seal_generation_tiling_edges`, `tombstone_mode_published_matches_overlay_branch`, `install_sealed_segment_pushes_segment_and_prefix_layer`): shuffled multi-slot batches under both `disk_enabled = false` and `true` with pinned P2 budget, comparing decoded term dictionary, `field_stats`, `live_docs`, materialized `SubfieldColumn` `dict`+`codes`, prefix layer, persisted `.seg`/`.pst`/`.sub` bytes, non-zero `doc_base`, and `has_tombstones` latch.
  - **T-lvm** (`state::id_layers::tests::t_lvm_*`): `LayeredIdMap` over both `LayeredDenseIdMaps` (partial folds, tier compaction with interleaved carry-over deletes, COW `zero_dead_slots` with scroll-pinned `IdChunk` + `dead.clear()`) and `DenseIdMaps` vs current overlays (`InMemoryIndex::densify`) and `densify_full` oracle at every freeze/publish/fold/compact/commit point.
- [x] Verification (`RUSTUP_TOOLCHAIN=1.91.1`, `systemd-run --user --scope` unavailable in this environment; all other cargo guardrails applied):
  - `cargo fmt --all -- --check`: PASS.
  - `cargo clippy --workspace --all-targets -- -D warnings`: PASS (0 warnings).
  - `cargo test -p surch-index -j 1`: PASS (14 suites, 254 passed, 0 failed, 0 ignored).
  - `cargo test -p surch-api -j 1`: PASS (59 suites, 903 passed, 0 failed, 6 ignored).

### M2 checklist (`ingest-m2` — generations under the existing lock, structural switch, still serial)

- [x] One unpublished generation inside `InMemoryIndex` (`PendingGeneration` = `IdLayerBuilder` + `SlotBuilder` + `HistoryOp` log); merges and densify stay inline, no new lock, no visibility change (read-triggered publish on the old `ensure_terms_ready` seam).
- [x] Layered id maps replace the four overlays (`forward_dirty`/`reverse_dirty`/`documents_dirty`/`deleted_since_dense` removed): `LayeredIdMap` over dense base + `published_layers` + current layer + `Arc<DeadBits>` (realtime tombstone bits at sequencing time, COW for scroll pins, cleared below the dense boundary at each fold).
- [x] History replay at publish: sequencing decides via `decide_*` against the layered `SequencerView` (published history + frozen layers + current layer, `now` captured once and logged in `HistoryOp`); publish replays `record_*_at` in exact order with a mismatch counter. Published `WriteHistory` is never mutated at sequencing time.
- [x] Published `DocumentIndex` is never dirty: writes go to the generation slot only; publish seals via `seal_generation` (disk/P2 pinned from the published index, serial-equal) and `install_sealed_segment` + trailing empty active; the builder-clone materialize path (`prepare_terms`/`install_terms` in production) is gone. Counters renamed `terms_materializations` → `publishes` (bench column `tmat` → `publ`).
- [x] Rotation at budget: `finish_generation_batch` publishes when summed slot bytes reach the flush budget (code default 256 MiB from D0, unchanged); densify folds published layers at the 1 M-doc budget (code default from D0, unchanged).
- [x] Merge floor + merge-on-publish: `SURCH_MERGE_FLOOR_DOCS` (code default 4096, `0` disables — the reversibility flag) counts sub-floor segments as floor-sized in tiered-run selection and collapses trailing sub-floor runs at publish (`merge_on_publish`, fan-in `< 2` disables both). `DocumentIndex::data_segment_count` and the mono fast-path gates (`postings_disk_backed`, `len == 1` readers) ignore the trailing empty active segment.
- [x] Densify folds the published layer stack into the dense base (`fold_published_layers`: append-only tail + streaming forward-FST merge-join + chunk-COW slot zeroing), replacing `densify_append_only`/`densify_full`/`compact_after_refresh`. `_refresh` = publish + fold + merge cascade + persist (unchanged protocol; unpublished or published-unpersisted generations are lost at crash exactly like unrefreshed overlays).
- [x] Scroll pins snapshot published layers + `dead` by COW `Arc` (pin forked at publish `Arc::make_mut`); `with_materialized_terms_reader`'s stale window is now “generation pending at guard time” with the same retry bound and fallback.
- [x] Tests: **T-diff** (`t_diff_serial_published_state_matches_serial_engine` — generation engine vs finalize-after-every-op serial oracle over a seeded 400-op script: per-op results/revisions, realtime GETs, counts, published term hits at every cut), **T-crash** (`m2_generation_crash` — unpublished and published-unpersisted cuts lose exactly the uncommitted ops with the committed sequence counter intact; committed cut survives). T-seal/T-lvm/T-hist from M1 stay green (T-lvm oracle side now drives the layered wiring; T-seal serial side pins the mono budget override).
- [x] Verification (`RUSTUP_TOOLCHAIN=1.91.1`; `systemd-run --user --scope` unavailable in this sandbox — no user bus — all other cargo guardrails applied):
  - `cargo fmt --all -- --check`: PASS.
  - `cargo clippy --workspace --all-targets -- -D warnings`: PASS (0 warnings).
  - `cargo test -p surch-index -j 1`: PASS.
  - `cargo test -p surch-api -j 1`: PASS.
- [x] Fix pass after the reviews of the first M2 build:
  - Seal parity: `merge_subfield_values` merges by dictionary, every entry interned in order. T-seal covers a multi-valued `name` with a real `name.raw`, several blocks, persisted bytes equal to the serial seal.
  - T-hist runs on the production `SequencerView` / `IdLayer`, with a delete and a recreate on either side of a publish.
  - Aggregations are not served from doc values while a generation is unpublished. Published dead documents no longer disable them: the walks skip them, only the counts taken from document frequencies decline. Compared with the `_source` path over published and unpublished overwrites and deletes.
  - A batch with a refused document is analyzed again from `_source` as a whole before anything reaches the slot: each document is inserted at most once and the sub-field dictionaries keep the doc-id order.
  - Merge-on-publish respects `SURCH_MERGE_MAX_DOCS`; only the segment fan-out limit overrides it, one adjacent pair at a time. Behind larger segments the collapse waits for the merge fan-in.
  - `index_field_has_values` reads the pending slot and the published statistics under one guard and does not publish.
  - Corruption fixed, present since `cda116c` (M2 build): after a reopen, a scroll fold or a densify, the next commit could write prefix postings out of order, and the index then refused to open. Regression test: `prefixes_written_after_a_reopen_survive_the_next_one`.
  - Ingestion: batches are grouped by field outside the lock (`document_index/batch.rs`) and merged field by field under it; dictionary fields are encoded in parallel at the seal, with the same bytes. Both run on a dedicated pool of at most 8 threads (`index_build_pool`).
  - `idmap_disk`: with an unreadable id-map file, aggregations answer again byte for byte as before the fault. These are the original assertions of `d940878`; `48d171f` had replaced them by an expected 500 because dead documents forced the `_source` path.
- [x] Verification of the fix pass (VM, Rust 1.91.1): `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test -p surch-index` and `cargo test -p surch-api` pass.
- [ ] Gate (`bulk_bench`, production env): NOT MET. Peak RSS is 1.06–1.14× Lot C (gate: ≤ 1×) and a publish holds the lock 0.4–0.6 s on average (gate: p99 ≤ 10 ms). The seal leaves the lock in M3. The owner decided on 2026-12-22 to merge to `main` despite these two (merged in PR #75, `f5e3b62453d424c3d0b5a72a01610a72002c822f`); the lock hold was fixed in M3-M4, and the RSS gate stays open for the jemalloc VM rerun (see Owner-accepted open gates above). PRO2-L VM, 32 vCPU, no other load, dataprep, 1 M docs, one run per cell by the conductor, exact counts; the long run on the final binary decides:

  | cell | Lot C docs/s | M2 docs/s | ratio | peak RSS MiB (Lot C / M2) | ratio | max hold ms (Lot C / M2) |
  |---|---|---|---|---|---|---|
  | 1 writer, 0 permille dup | 7279 | 10394 | 1.43 | 1515 / 1613 | 1.06 | 1105 / 489 |
  | 8 writers, 0 | 7980 | 27882 | 3.49 | 1705 / 1931 | 1.13 | 1212 / 749 |
  | 30 writers, 0 | 8201 | 28061 | 3.42 | 2233 / 2471 | 1.11 | 1827 / 510 |
  | 1 writer, 10 | 7673 | 10450 | 1.36 | 1514 / 1624 | 1.07 | 983 / 476 |
  | 8 writers, 10 | 7872 | 29253 | 3.72 | 1788 / 1894 | 1.06 | 1469 / 532 |
  | 30 writers, 10 | 8458 | 25712 | 3.04 | 2234 / 2552 | 1.14 | 1494 / 544 |

  - Throughput ≥ 0.95×: met in every cell.
  - Peak RSS ≤ Lot C: NOT MET, 1.06–1.14×. Cause: `bulk_bench` runs on glibc malloc, which keeps freed memory in one arena per allocating thread, and M2 allocates slot and seal memory from many threads (`batch.rs`, `postings.rs`, both through `index_build_pool`). With `MALLOC_ARENA_MAX=8`, 1 M docs, 8 writers, one run each: Lot C 1708 MiB, M2 1629 MiB (0.95×), docs/s 5944 against 12418. The server uses jemalloc (`surch-api/src/main.rs:11`): its peak RSS is not measured.
  - Dedicated pool against the global rayon pool, two rounds, VM: 30 writers max hold 717 and 676 ms → 474 and 525 ms, peak RSS 2564 and 2625 MiB → 2505 and 2590 MiB, docs/s 24344 and 24677 → 26499 and 25090; 8 writers max hold 650 and 701 ms → 538 and 481 ms, peak RSS 1976 and 1931 MiB → 1860 and 1896 MiB, docs/s 27022 and 25279 → 29457 and 29046. Kept.
  - Publish hold p99 ≤ 10 ms append-only: NOT MET. A rotation seals 256 MiB inline under the store lock (`publish_generation` in `surch-api/src/state.rs`, `seal_generation`): mean 406–562 ms, max 745 ms, about 98 % of it in the seal; replay takes 7–12 ms. The seal leaves the lock in M3 (background seal lane); merges and densify in M4. Small read-triggered publishes: mean 46 ms, p99 86 ms, measured on the workstation before the change that makes the collapse wait for the fan-in; not measured since.
  - Publish hold on G2 ≤ 50 ms: not covered, the run triggers no publish.
  - Read-after-write ≤ 0.5× Lot C: unknown, no Lot C binary with the raw mode was built. M2 search p50 54.7 ms, p99 178 ms on the loaded workstation.
- [x] G1 memory: with one published dead document `index_covers_live_documents` (`surch-api/src/state.rs`) declined, and `run_doc_values_aggregations` (`search_doc_values_aggs.rs:341`, `:374`) then read every matched `_source` at once, for each search. 500k docs, 30 writers, 16 searchers, one run each on the VM: peak RSS 45.5 GiB before the fix (`c7338d7`), 6.2 GiB after; wall 129 s against 33 s; search p99 1908 ms against 6 ms. Max publish hold stays at 1.6 s, with a seal of 85 ms at most: the rest is the inline merge and the replay, not broken down.

### M3 checklist (`ingest-m3-opus` — per-index writer outside the store lock)

- [x] `IndexWriter` (`crates/surch-api/src/state_index_writer.rs`): gate (shared by batches, exclusive for administration, a waiting exclusive holder goes first), sequencer, LIFO slot leases (`SURCH_WRITER_SLOTS`, default a quarter of the cores between 1 and 8). Lock order: see the module header.
- [x] `InMemoryIndex` is the published view only. The writer owns `SourceStore` and `WriteHistory`, each behind an `RwLock`; the view reads through a pin of the source.
- [x] Prepare resolves the `_id`s against an immutable snapshot of the id maps (forward FST included); under the sequencer only the newer layers are looked up again.
- [x] Background seal lane (`surch-seal`, started on demand). A write takes the store lock to install a sealed generation, and to show a mapping it extended. A full generation is rotated only when none is frozen and unpublished; a writer that fills the next one meanwhile helps or waits, and is never rejected. A read freezes the current generation whatever the queue holds. Generations are sealed and installed one at a time per index.
- [x] Oversized bulks are sequenced in chunks of 1 024 documents and about 2 MiB of request JSON. Partial updates and batches with an unknown field run under the sequencer.
- [x] `_source` blocks are compressed and written after the sequencer hold. The block directory is chunked, so growing it after a pin copies one chunk at most.
- [x] Realtime GET / `_mget` through the live version map; `_count` immediate and exact; a search still publishes the pending writes first.
- [x] Single-document writes run on `spawn_blocking`. Refresh, commit, mapping, settings, snapshot and alias removal drain the writer behind the exclusive gate.
- [x] The seal merges and encodes the fields of the slots in parallel (`PostingsBuilder::build_union`, `union_by_key`), same bytes (T-seal unchanged).
- [x] G1 memory: with writes always pending, each aggregation declined the columns and read every matched `_source` (more than 12 GB, run not finished). The column walk now only asks that the published index and the published id maps agree (`published_index_is_complete`); the counts taken from document frequencies keep the stricter condition.
- [x] Tests (`crates/surch-api/src/state_index_writer_tests.rs`, seeded, no new dependency):
  - **T-diff, concurrent schedules**: 24 seeds of 500 steps; four logical writers, two seal lanes, reads, refreshes, `PUT _mapping` and scrolls, against a serial engine and a model, at every publish cut.
  - **T-pause** (a)(b)(c), **T-stress** (30 writers, 4 searchers with scrolls, a refresher), mapping evolution (field at document 0 and 250, concurrent dynamic batches, `PUT _mapping` between prepare and sequence), retry of a committed bulk, of a bulk in flight, and of a dropped HTTP request.
  - Fault injection: six faults seeded in the writer (stale id resolution, lost old or intra-generation tombstones, seal that does not wait for its batches, rebase that drops a pending layer, stale mapping accepted) each fail at least one of these tests. Two were first missed; the live counts are now compared at every cut.
  - Tests adapted to the new access paths, assertions unchanged: the id-map oracles read the pending generation through `realtime_*`; `bulk_lot_c_value_kinds_parity_on_intra_batch_kind_change` publishes before it reads the published kinds.
- [x] Verification (workstation, Rust 1.91.1): `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings` pass; `cargo test -p surch-index` 262 passed, 0 failed; `cargo test -p surch-api` 933 passed, 0 failed, 6 ignored.
- [x] Verification of the review fixes (VM, Rust 1.91.1): fmt check and workspace clippy `-D warnings` pass; `cargo test -p surch-index` 262 passed, 0 failed; `cargo test -p surch-api` 945 passed, 0 failed, 6 ignored. Throughput was not measured again after the fixes.
- [x] Independent review (NO-GO on one P0), findings checked in the code and all confirmed:
  - P0-1: creating an index that exists persisted it under the bare store lock, and could take a generation from the seal lane (lost generation, unusable index) or deadlock sequencer against store. Index creation now goes through the admin drain; the direct publish refuses a generation it does not own (`RefreshError::Busy`) and leaves it queued. Regression tests hold the lane before the seal and before the publish, then check count, GET, search and reopen.
  - P2-1: the module header gives the order the code follows, with the two leaves held together and the one `store -> seq` exception.
  - P2-3: generations of one index are sealed and installed strictly in turn, so a seal reads the integrity budget its predecessor left.
  - P2-4: chunks are bounded in bytes too.
  - P2-5: deletion and creation of the index under racing writes; deletion between the preparation of a batch and its sequencing; crash image and refresh with a seal in flight; stress with a data directory; T-pause (a) runs on any machine; the concurrent tests run again with compressed `_source` in a child process.
- [ ] Gates on the dedicated 32-vCPU VM, 30 writers unless stated, run by the conductor on `1182126` (same code as `5303d14`, before the fixes of the review):

  | cell | docs/s | other |
  |---|---|---|
  | 1 M docs, 0 permille dup | 81793 | |
  | 1 M docs, 10 permille | 74622 | |
  | 1 M docs, 8 writers, 0 / 10 permille | 50516 / 41360 | |
  | 1 M docs, 1 writer, 0 / 10 permille | 10476 / 9954 | M2: 11211 / 11032 |
  | 10 M docs, 10 permille | 47336 | longest store-lock hold 22.1 s, one inline merge |
  | HTTP, 10 s timeout, 2 M docs | 75627 | 0 lost, max 1.7 s, exact count |
  | G1 | 25934 | peak RSS 5.2 GB, longest search 5.1 s |

  - Sequencer p99 ≤ 8 ms: NOT MET. 8.4 to 9.4 ms at 1 M docs, 33.6 ms on 100 % partial updates (merged under the sequencer until M6).
  - 80 000 docs/s target: met at 1 M docs without duplicates, NOT MET at 10 permille (74 622), over HTTP (75 627) and at 10 M docs (47 336). The 42 500 floor is met in each of these write-only cells.
  - 1 writer: 7 % and 10 % below M2.
  - Longest store-lock hold: 22.1 s at 10 M docs, the inline merge that M4 takes out of the lock.
  - Peak RSS against Lot C, and under jemalloc: missing source, no VM number recorded here.
- [x] Indicative numbers, before the VM runs: shared workstation (load 10–24), one run per cell, binaries back to back, production env, `--mapping dataprep`.

  Throughput, 300 k docs. At this size at most one generation is published, so background sealing hardly shows here:

  | cell | Lot C docs/s | M2 docs/s | M3 docs/s | M3 / Lot C | M3 sequencer p99 ms |
  |---|---|---|---|---|---|
  | 1 writer, 0 permille dup | 16320 | 20151 | 17762 | 1.09 | 1.4 |
  | 1 writer, 10 | 16196 | 19581 | 20032 | 1.24 | 2.9 |
  | 8 writers, 0 | 18063 | 59795 | 72844 | 4.03 | 2.9 |
  | 8 writers, 10 | 16800 | 58973 | 68880 | 4.10 | 4.7 |
  | 30 writers, 0 | 18669 | 65595 | 145115 | 7.77 | 4.7 |
  | 30 writers, 10 | 18927 | 63656 | 134430 | 7.10 | 7.3 |

  HTTP harness, 30 writers, 10 permille dup, 10 s timeout, 1 M docs (the smallest size its full scale accepts). 0 retried, 0 lost, exact count for every binary:

  | binary | docs/s | p99 ms | max ms | peak RSS MiB | RSS / Lot C |
  |---|---|---|---|---|---|
  | Lot C | 18992 | 1813 | 2633 | 2400 | 1 |
  | M2 | 54877 | 927 | 1038 | 2706 | 1.13 |
  | M3, run 1 | 124110 | 315 | 469 | 2953 | 1.231 |
  | M3, run 2 | 109469 | 521 | 1311 | 3004 | 1.252 |

  G1, 500 k docs (its minimum), 30 writers, 16 searchers: M2 20998 docs/s, peak RSS 6529 MiB; M3 92345 and 93420 docs/s, 2136 and 1906 MiB. Longest search 2.9 s on M2, 4.0 and 3.9 s on M3.

  - 30 writers ≥ 42 500 floor and 80 000 target: reached here.
  - docs/s rising from 1 to 8 to 30 writers, and ≥ Lot C at 1 writer: reached here.
  - Sequencer p99 ≤ 8 ms per batch: reached for index operations. NOT MET for partial updates (G2, 30 writers): p99 13.6 ms at 50 % and 18.9 ms at 100 %, because updates are merged under the sequencer in this lot. Single holds up to 56 ms were seen on the loaded workstation, cause unknown.
  - Peak RSS ≤ 1.25× Lot C: NOT MET with margin, 1.231 and 1.252 on two runs with glibc malloc. In the throughput mode at 300 k docs, whose generation never fills, the 30-writer process is at 1.34. An early build limited to 4 malloc arenas was at 1.07 (300 k docs, scaled-down budgets). The server uses jemalloc: not measured.
- [ ] Known limits, left to later lots:
  - Merges and densify still run in the publish section, under the store lock (M4). On G1 the longest publish hold was 7.8 and 264 ms; it grows with the size of the merge, and writes wait for it.
  - A search waits for the seal of the generation it needs, hence the longest searches above (M5).
  - One seal thread per active index (review P2-2, for M6): the design asks for one shared background lane. The code starts one `surch-seal` thread per index that has a frozen generation, and the thread ends when the queue is empty. Idle indices keep none, but N indices written at once have up to N threads. M6 has to bound them with a small process-wide set, where a seal that waits for the inserts of its generation must not hold up the other indices.

### M4 checklist (`ingest-m4-opus` — merges, folds and forward maps off the lock, with M4b)

- [x] Merge lane (`crates/surch-api/src/state_merge_lane.rs`, `crates/surch-index/src/document_index/merge_lane.rs`): plan under the store read lock, cancellable build with no lock, install under the store write lock by swapping the run. The install finds its run by documents and layout, refuses it when the index moved on, and carries over the deaths of the meantime.
- [x] A failed merge leaves the published list untouched, is retried with a backoff, and blocks commits until a retry succeeds or it is no longer due.
- [x] A commit waits `SURCH_COMMIT_MERGE_WAIT_MS` (default 2 000) for the merge in progress, then cancels it; it is planned again after the commit. After three cancelled merges in a row the commit goes on beside the merge.
- [x] Fold lane, which replaces densify (`crates/surch-api/src/state_fold_lane.rs`): the dense maps are immutable chunks and a stack of forward FSTs, one per fold. A fold adds one chunk and one FST. FSTs of similar sizes are merged on a lane of their own. Dead documents stay in `dead` until a commit empties their slots, copying a chunk only when a scroll reads it.
- [x] No format change: a commit with a data directory leaves one forward FST, prepared behind the gate of the index and off the store lock.
- [x] Prefix layers are immutable and merged in the background too (`document_index/prefix_layers.rs`). A publish joins the small ones, except those an open scroll reads.
- [x] Back-pressure is a bounded wait only (1 s at most per full generation when a lane lags). No write is rejected.
- [x] `strong_count` audit. No production code decides from it whether shared data may be changed any more:
  - removed: `scroll_tail_start`, `scroll_reader`, `active_segment_shared`, `resume_after_scroll`, `compact_scroll_prefixes`, `compact_scroll_chunks`;
  - `DocumentIndex::clear` and `tombstone_docs` use `Arc::get_mut`, which cannot succeed while another owner exists;
  - kept: `scroll.rs` (the `Weak` permit of a scroll) and `ScrollPins` (the `Weak` pin in the view of a scroll). Both only ask whether the scroll is still open; a late answer costs memory or a skipped join, never data;
  - tests only: `SourceSegment::reset`, `shares_segments`, and assertions.
- [x] Merge of `ingest-m3-opus` (review fixes of M3). Creating an index that exists now goes through `commit_write`.
- [x] Tests, on top of those of M1 to M3, whose assertions are unchanged. The T-lvm tests now drive the production fold and FST merge instead of their unwired models:
  - **T-pause (d)(e)**: the old version is in a segment being merged, or in an id layer being folded; a scroll pinned across the merge of its own segments.
  - Merge failure on the lane; merge and fold overtaken by a rebuild; commit that interrupts a merge; small segments behind a long merge.
  - **T-crash with a lane in flight**: seal, publish, merge build, merge install, fold install.
  - **Chaos**: 16 writers of mixed operations, 8 readers with scrolls, commits, snapshots and expunges on tiny budgets; exact count, no ghost, exact scores against a serial index after an expunge, then again after a reopen.
- [x] Verification (VM, Rust 1.91.1) on `a3c7e91`: `cargo clippy --workspace --all-targets -- -D warnings` passes; every test binary and the doc tests of `surch-index` and `surch-api`: 1 220 passed, 0 failed, 6 ignored. `cargo fmt --all -- --check` passes. The binaries were run six at a time, not through one `cargo test` call. The next commit only changes `bulk_bench`: clippy on that binary and a smoke run.
- [x] Failures on the way, fixed: a commit waited without limit for a small paused merge; a restored snapshot lost its layout on its first commit; the first version of the prefix join replaced layers a scroll was reading (caught by `read_triggered_publishes_share_one_layer`); the bound guessed in a new test of the merge policy was too low, and is now derived from the policy.
- [x] Independent review (GO, no P0 or P1, ten P2s), each finding checked in the code:
  - Fixed: merges made due while a commit holds the lane start when it lets go (P2-1); deleting an index cancels its small merges (P2-2); the column pass looks at the cancel flag for each source, and a commit gives an interrupted merge `SURCH_COMMIT_MERGE_WAIT_MS` to stop, then goes on beside it (P2-3); `expunge_deletes` starts again after a refused install (P2-4); a fold given up releases its layers (P2-5); a direct publish that returns `Busy` merges nothing (P2-9); the hooks report a failed merge as not settled (P2-10).
  - Found while checking: `expunge_deletes` also reported success when a commit held the lane, and `wait_for_lanes` ran past its deadline when a fold kept failing. Fixed.
  - Tests added (P2-6): commit beside a merge, with the deaths written in the segments being merged; `PausePoint::TierInstall` with deletes and overwrites racing the merge of the forward maps. Five of the old defects, put back one at a time, each fail a new test: P2-1, P2-4, P2-5, P2-9, and an install that ignores the deaths a commit wrote.
  - Rejected in part (P2-6, item 4): the number of dead slots after an expunge is not 0. A merged segment keeps its document range, so a dead document keeps its slot and loses its postings. The chaos test now asserts that: live slots equal live documents, and the frequency of each word is exact.
  - Not covered: the injection of a failing fold build (P2-6, item 3).
  - Left to M6: P2-7 and P2-8, under the known limits.
  - Verification of these fixes (workstation, Rust 1.91.1): fmt check and workspace clippy `-D warnings` pass; `surch-index` 265 passed, `surch-api` 960 passed, 0 failed, 6 ignored, test targets built a few at a time. Throughput was not measured again.
- [x] `bulk_bench --mode http-timeout` also reports docs/s per third, lock holds, time to quiescence, reopen and first write.

HTTP harness, VM, 30 writers, 10 s client timeout, one run per cell. "M4" is `cc3f6de` (merge lane only), "M4b" the commit given:

| docs | binary | docs/s | / Lot C | p99 ms | max ms | retried | lost docs | `_refresh` s | peak RSS MiB |
|---|---|---|---|---|---|---|---|---|---|
| 10 M | Lot C | 10069 | 1 | 9467 | 10004 | 180 | 6500 | 5.6 | 13964 |
| 10 M | M3 | 49826 | 4.95 | 4499 | 10003 | 180 | 0 | 7.9 | 14474 |
| 10 M | M4 | 78912 | 7.84 | 1150 | 2404 | 0 | 0 | 9.2 | 12231 |
| 10 M | M4b, `d51ca22` | 84199 | 8.36 | 285 | 724 | 0 | 0 | 9.0 | 12493 |
| 29.4 M | M4 | 69461 | – | 1729 | 4866 | 0 | 0 | 19.4 | 30187 |
| 29.4 M | M4, second run | 68097 | – | 1756 | 4515 | 0 | 0 | 19.9 | 30402 |

The second M4 run at 29.4 M was first recorded here as M4b. The build of M4b had failed, and the script ran the `cc3f6de` binary again (same sha256). **M4b has not been measured at 29.4 M.**

Counts are exact in every run without a loss. A 10 M run of `a3c7e91` at 69 679 docs/s is left out: it shared the VM with another bench.

Throughput mode, VM, 10 M docs, 30 writers, 10 permille dup, longest store-lock hold of a publish: M3 47 336 docs/s and 22.1 s; M4 74 708 docs/s and 2.0 s, a densify; M4b (`a3c7e91`) 79 861 docs/s and 2.0 ms. This last run may have shared its last seconds with the run left out above.

Gates:

- [x] 10 M docs, 30 writers, over HTTP: 0 lost; last third at 1.04x the first (82 280, 84 948, 85 426 docs/s); p99 285 ms; max 0.72 s.
- [x] Store-lock hold of an install, 10 M over HTTP: publish max 3.8 ms, merge 0.49 ms, fold 0.01 ms. The stall of a reader was not measured itself: this run has no reader.
- [x] Back to few segments within 60 s: 12 segments at the end of the writes, 2 once quiet, 27.7 s after the `_refresh` (9.0 s). The segment count of Lot C on this run is unknown.
- [x] Exact scores against the serial index after an expunge (chaos test).
- [ ] 80 000 docs/s sustained: met by M4b at 10 M over HTTP. Unverified at 29.4 M, where M4b was not measured. The merge lane alone does not reach it there: 69 461 and 68 097 docs/s. The 0.90x gate between thirds is unverified at that size too.
- [ ] No loss against M3 at 1 M docs: unverified. The only cells of the final code shared the VM with another bench; M4b / M3 there: 0.99 with 30 writers, 1.02 with 8, 1.08 with 1.
- [ ] Peak RSS ≤ 7.5 GiB: unverified. The harness keeps its whole corpus in the same process and reaches 12.2 GiB at 10 M and 29.7 GiB at 29.4 M. At 10 M it is 0.89x Lot C and 0.86x M3. The server alone, under jemalloc, was not measured.
- [ ] Reopen and first write ≤ Lot C: unverified, no Lot C number. M4b at 10 M: reopen 9.6 s, first bulk 0.64 s.
- [ ] G1 (searches during writes) and G2 (updates): not run on M4.

Known limits:

- With a data directory, a commit that races with writes holds the writes of its own index while it merges the forward FSTs into one, a time that grows with the index. Searches and other indices go on. Lifting it needs a format with several FSTs, or an off-lock commit.
- Segments of up to 4 096 documents may be merged beside one long merge of the same index, and a long FST merge beside a long segment merge: more than the "one merge and one densify" of the review, so that neither segments nor FSTs pile up.
- For M6 (review P2-7): the P2 integrity cap is not a hard bound. A merge plan takes what the published segments leave of the budget, without counting the other builds in progress. Besides the seal, an index may have one merge on the main lane and one of small segments: up to three times the remaining budget for a moment. The decoded content does not depend on it. M6 has to reserve the budget of the builds in progress.
- For M6 (review P2-8): one thread per lane and per active index, not a shared lane. M3 recorded it for `surch-seal`; M4 adds `surch-merge`, `surch-fold` and `surch-ids`, so N indices written at once have up to 4N threads. Idle indices keep none. Long merges, of segments and of forward FSTs, are bounded in the process by a permit: an eighth of the cores, between 1 and 4. M6 has to bound the threads too.
- An `_id` lookup may visit up to 16 or so forward FSTs between two commits; its cost at that depth was not measured on its own.

### M5 checklist (`ingest-m5-opus` — refresh policies, and commits beside the writes)

- [x] `index.refresh_interval`, when it is set (`crates/surch-api/src/state_refresh_policy.rs`): a duration or `-1`, live through `PUT _settings`, 400 for an invalid value. One process-wide thread publishes the indices that are due. `refresh=wait_for` waits for the next publish. A periodic refresh publishes and never commits. Unset: reads trigger the visibility as before.
- [x] `_refresh` runs on `spawn_blocking`, and commits beside the writes, searches and merges of its index (`crates/surch-api/src/state_commit.rs`). It pins one published state (segments, id maps, history of the same publish), writes it with no lock, and takes the store lock only to record it. It no longer waits for a merge nor interrupts one.
- [x] What it answers for is unchanged: every write acknowledged before the request is visible and durable. A write acknowledged meanwhile may or may not be in the commit. Contract and crash states: `docs/ops/persistence.md`.
- [x] Less work in a commit: files written in parallel; forward FSTs built in parallel, cut by prefix and stitched (`state_tier_build.rs`); a segment that only lost documents keeps its data files; the aliases are written only when they changed.
- [x] Work done earlier: a lane `fsync`s and hashes segments of 8 MiB or more and full 64 MiB pieces of `_source` ahead of the commits (`state_sync_lane.rs`). The commit still `fsync`s every new file it names. When a background `fsync` fails, the index refuses every commit until it is opened again: the system reports such a failure once, and the commit's own `fsync` could miss it.
- [x] Commits, deletes, restores, mapping and settings changes of one index take turns. The other commits (create, mapping, settings, snapshot, restore) still hold the writes of their index while they write.
- [x] No change of the on-disk format, no new dependency, no `unsafe`, no 429.
- [x] Merge of `ingest-m4-opus` (`e223e0d`). From its second review: P2-R1 done (one pin per fold plan; see P2-2 of the review below); P2-R3 not done, the hook stays fail-closed.
- [x] Tests added:
  - T-vis over HTTP, for each policy (`crates/surch-api/tests/refresh_interval.rs`); 64 readers share one seal cycle; `-1` turned into `1s` during a load; `_count` against hits under each policy; a periodic refresh commits nothing.
  - **T-crash during a refresh**: images of the disk at four steps (nothing written, files written, manifest renamed, not recorded yet), with writes, overwrites and deletes meanwhile; each reopens at the previous or at the new commit, whole. An image shows the order of the steps, not the loss of a page cache: **the loss of power is not covered**.
  - A delete, a settings change and a creation wait for the commit; a failed commit changes nothing and reuses no file name; deletes alone keep the data files; what was synced ahead is committed with the right hashes; a failed background sync fails the commits; a refresh beside a long merge; the parallel FST against the serial one.
- [x] Existing tests changed, no assertion removed or weakened:
  - `a_commit_interrupts_a_long_merge` and `a_commit_goes_on_beside_a_merge` commit by creating an index that exists: a `_refresh` does not interrupt a merge any more.
  - The fixtures of two search test files drop `refresh_interval: 30s`, which was ignored until now.
- [x] Failures on the way, fixed: a thread of the commit read the clock again and could drop other deletes than the pin had (found with a pinned clock); it threw away the fold it had made; `persist_segments` took names it did not use; the sync lane wrote the same files as the commit in progress.
- [x] Verification (workstation, Rust 1.91.1): `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings` pass. `surch-api`: 981 passed, 0 failed, 6 ignored, final code. `surch-index`: 265 passed, `surch-store` and `matchid-replay`: 53 passed, 0 failed, on `7aa7ffd`; the commit after it only changes `surch-api`. The `surch-api` targets were run in four `cargo test` calls (two halves of the integration tests, library and binaries, doc tests), for lack of disk space.

- [x] Independent review (NO-GO on one P0, no P1, eight P2s), each finding checked in the code:
  - P0-1, confirmed and fixed: the sync lane waited for the store lock holding `synced`, which a commit that owns the index (settings, mapping, create on an existing index, snapshot pin) takes under the store lock. Both then waited for ever, and the whole server behind them. The lane now plans with a copy. No other lock is held that way in the commit, sync, fold and publish code. Tests: the plan of the lane blocked on the store holds nothing; eighty such operations beside a lane that always has work, each within a bound.
  - P2-1, confirmed and fixed: a commit waits for the background `fsync` in progress before its last check, and none starts until its manifest is there.
  - P2-2, rejected: installing a fold does drop the pins of the other plans, but every plan starts at the oldest published layer, which that install takes away. The others are refused with or without their pin; keeping it would only hold up the joins of the layers. Said in the code, and shown by a test.
  - P2-4: the header of `state_index_writer.rs` gives the order the code follows. P2-5: the ticker names every field of the state it rebuilds. P2-6: commit turns are first come, first served. P2-7: `docs/ops/persistence.md` describes the refusal of commits and the trim.
  - P2-3 and P2-8: recorded under the known limits, no code.
  - The old P0-1 and P2-1, put back, fail the three tests written for them; the first operation beside the lane then never ends. P2-5 and P2-6 were not put back: the turns have a test of their order, the ticker has none for the two fields.
  - Verification of these fixes (workstation, Rust 1.91.1): fmt check and workspace clippy `-D warnings` pass; `surch-api` 986 passed, 0 failed, 6 ignored; `surch-index` and `surch-store` 318 passed, 0 failed. The `surch-api` targets were run in parts. Throughput and `_refresh` times were not measured again.

Workstation, 300 000 documents, shared disk: trends only. M5 against Lot C and `bulk_bench-m4final`, back to back, throughput mode, 16 writers, batches of 1 000:

| dup | Lot C docs/s | M4 | M5 | M5 / Lot C | M5 / M4 |
|---|---|---|---|---|---|
| 0 %, run 1 | 17 507 | 86 667 | 75 457 | 4.31 | 0.87 |
| 0 %, run 2 | 22 302 | 88 272 | 85 888 | 3.85 | 0.97 |
| 10 % | 24 922 | 92 650 | 90 717 | 3.64 | 0.98 |

Five more pairs at 0 % (medians): M4 91 994, M5 90 793, 0.99. One value ranges from 72 000 to 96 000 on the same binary. These runs were made before the last commit, which does not touch the write path.

`_refresh` after 300 000 documents over HTTP. "Before" is this branch with the M4 commit and the timers of M5. Eight interleaved pairs, final code: median 1.21 s against 1.43 s; 0.66 to 1.92 s against 0.74 to 1.84 s. The seal of the last generation takes 0.53 to 0.64 s of it, and 99 MB go to the disk either way. **The gain at this size is small.** The time a commit holds the writes of its index goes from 0.6 to 7.5 s to none.

Three M5 refreshes took 8.7, 70 and 90 s, all of it in `fsync`, while other builds shared the disk; one of the old binary took 7.6 s. Sixteen M5 runs watched since took at most 1.92 s. **The cause of the three is unverified.**

G1, 300 000 documents, 16 writers, 16 searchers, no request cache:

| policy | bulk / alone | longest search | visibility lag, worst |
|---|---|---|---|
| `1s`, two runs | 0.94, 0.93 | 38 ms, 34 ms | 3.4 s, 3.5 s |
| unset, M5 | 0.98 | 3.4 s | 3.3 s |
| unset, before | 1.03 | 3.3 s | 3.2 s |

The load lasts three seconds and one seal takes 2.7 s of it: the search percentiles say nothing at this size, most searches found an empty index. A longer run with 2 writers and batches of 50 fell in the slow period of the disk: bulk / alone 0.24 with `1s`, 0.19 unset, 0.13 before; longest search 2.1 s, 4.8 s, 1.5 s.

Gates, to be measured on the VM:

- [ ] Default policy, no loss of throughput against M4: 0.99 on the workstation, within the noise. Unverified at 10 M.
- [ ] `_refresh` after 10 M docs in 3 s or less, with an exact `_count`: unverified.
- [ ] G1 with `refresh_interval`: bulk at 0.85x or more: 0.93 on the workstation at 300 000 docs, 0.24 in the slow run. Unverified at size.
- [ ] G1, search p95 at 1.5x the idle p95 or less: unverified.
- [ ] G1, visibility lag p99 within the interval plus a seal: 3.5 s for 1 s plus 2.7 s, one probe. Unverified at size.
- [ ] G1, no search of several seconds: 38 ms at most in the two short runs, **2.1 s in the slow one**. Unverified at size.

Known limits:

- With an explicit policy, writes also become visible when a generation reaches the flush budget, at any commit (the idle commit of small indices included) and at an administrative change, even with `-1`.
- A client that sets an interval (`mapping_real.json` and `mapping_dataprep.json` say `30s`) and counts without a `_refresh` now sees the last publish. The value was ignored before.
- When the `fsync` of a commit itself failed, a later one could succeed on the same data, as before M5. Closed in M6.
- One more thread per index being written, `surch-sync`: M6 has to bound it with the others.
- Review P2-3: a `_refresh` copies the whole write history (16 bytes per rewritten document, plus its slots) while no generation can be published. The loads of the gates only append and do not show it. To measure on an index with many updates before optimising.
- Review P2-8: the deprecated snapshot export publishes on an async worker (`crates/surch-api/src/snapshot.rs`), which may take seconds. It already read and packed the index there.
- A commit that owns its index may wait, under the store lock, for one background `fsync` more.
- A commit still rewrites the id maps of the whole index when they changed: a time that grows with the index, now outside every lock.

### M6 checklist (`ingest-m6-opus` — generic write paths)

- [x] Optimistic partial updates (`crates/surch-api/src/state_index_writer.rs`): the document is read, merged, analysed and serialised before the sequencer, and applied only if the `_id` still resolves to the document it was read from. Every write gives the `_id` a new internal id, never used again, so a delete followed by the same document is seen too. Otherwise the update is done again under the sequencer, as before, with no extra attempt of its own. An update that follows another write of its `_id` in the same chunk is always done there. `retry_on_conflict` keeps its meaning. A sequencer hold covers 64 updates at most.
- [x] Single-document writes: measured first. The rebuild that made them slow went away in M3. What was left is the memory gauges, computed again after each `PUT` and `DELETE` by reading every document of the index: they are now computed when Prometheus asks for them, and at most a twentieth of the time.
- [x] Shared background threads (`state_background.rs`): seals, folds, merges and syncs of all the indices run on a few threads, in three classes (short, long, disk). One piece of work per turn, first come first served. A job that cannot go on leaves its thread, and whoever is in its way submits it again. Closes review P2-2 of M3 and P2-8 of M4.
- [x] One memory budget for the writes that are not published (`state_write_buffers.rs`, `SURCH_INDEXING_BUFFER_BYTES`, 1 GiB): past it the largest open generations are closed first, no write is rejected. An index nobody writes to for 5 s publishes, then drops its writer state.
- [x] Integrity budget shared by the builds in progress (`integrity_budget.rs`). Closes review P2-7 of M4.
- [x] Disk reserved for `_source`. **Defect found in M6, present on `main` and in every lot before it: each index reserved 64 MiB with `posix_fallocate` as soon as it was created or written to.** A G4 run with 1 000 indices filled the disk of the workstation. An index now reserves nothing at first, then pieces of 64 KiB, then at most 64 MiB past what it holds; the unused end is given back when it is idle and at each commit. A write that finds the disk full fails with a 500 `i_o_exception` and changes nothing.
- [x] The tests remove their temporary directories, also when they fail.
- [x] No change of the on-disk format, no new dependency, no new `unsafe`, no 429.
- [x] Tests added (`crates/surch-api/src/state_shared_work_tests.rs`, `generation.rs`, `integrity_budget.rs`): updates racing every other write against the serial order, conditions included; chains of updates in one batch; T-stress of updates only, 30 writers on 100 ids; 24 indices sealed, folded and merged by one thread of each class; a job that waits holds no thread; deletion and creation again with jobs queued; a tiny memory budget; an idle index lets everything go, also while it is written to; disk blocks of 200 small indices; a disk that fills up; concurrent builds within the integrity cap.
- [x] Existing tests changed, no assertion removed or weakened:
  - `bulk_lot_c_paths_dispatch_expected_fast_and_fallback_routes`: an `_update` now takes the prepared path.
  - The tests that read the Prometheus page pass it the state, whose gauges it computes.
  - The tests of the source store follow its functions, which may now fail; the helpers that made temporary directories return a guard.
- [x] Independent review (NO-GO on one P1, no P0, six P2s), each finding checked in the code:
  - P1-1, confirmed and fixed: the last batch inserted into a frozen generation ran its seal and its publish itself, in a `Drop`, with the gate held, instead of queueing them. The test of that case now checks which thread seals.
  - P2-1, confirmed and fixed: a panic in the work of a lane forgot what had come up meanwhile. Test added.
  - P2-2, done: the hold that finds the documents of the updates is added to the hold that applies them, so the figure is the total of a chunk, not its longest single hold.
  - P2-4, done: one warning when the file system cannot reserve disk space.
  - P2-3, P2-5 and P2-6: under the known limits, no code.
- [x] Second and third reviews (GO, no P0 or P1): the fixes above, then the closing of a state. Two comments added; a test and a counter corrected.
- [x] **Defect found by the CI of the pull request, older than M6: the lane threads held a copy of the state, and with it the lock of its data directory, after the last handle was dropped.** Reopening the directory at once could fail ("already in use"); a helper of the unit tests retried for that reason since M3. Jobs, parked seals and the thread of the refreshes now hold weak references (`state_closing.rs`). Dropping the last handle starts no more work, cancels merges and folds, and waits for the pieces in progress, 60 s at most. The retry of the helper is gone. Tests: 40 rounds of drop and reopen with seals, folds and merges due; a drop that waits for a paused seal.
- [x] P1-1, P2-1 and the defect of the lock, put back together, fail the four tests written for them.
- [x] Verification (workstation, Rust 1.91.1, final code): `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings` pass. `surch-api` 1 005 passed, 6 ignored; `surch-index` 268; `surch-store` 53; `surch-demo` 75; 0 failed, no temporary file left. `surch-api` was run in parts, for lack of disk space. The tests of the crates M6 does not touch were not run.
- [x] The same `surch-api` and `surch-index` suites on two cores with two test threads: 1 003 and 268 passed, **2 failed**, both with a 429 of the search queue, which has two places per core: `id_maps_on_disk_answer_fail_and_write_like_the_heap` (older than M5) and `wait_for_answers_at_the_next_periodic_publish` (M5) send more searches at once than it takes. The second one also failed in the CI of the pull request. Fixed in the tests, no assertion removed: they send two searches at a time, and the second also checks each publish without the queue. Then, on two cores: both files five times, and all the integration tests of `surch-api` once, 530 passed, 0 failed.
- [x] **Defect found while looking at file descriptors, older than M6: with `SURCH_POSTINGS_DISK=1`, a seal that could not create its file (no file descriptor, no space) lost the postings of acknowledged documents.** They did not match any more, and every later commit was refused. A seal now keeps its bytes in memory when the disk refuses them, with a warning (`crates/surch-index/src/spill.rs`). A merge fails instead, keeps its inputs, and is tried again after 1 s, then twice as long each time, up to 60 s; the index refuses commits until it succeeds.
- [x] File descriptors: a small idle index holds one file instead of three, before and after a restart. Segments of 256 KiB or less share files of 4 MiB between all the indices; `_source` is opened by the first write or commit; a reopened index reads id and prefix tables of 256 KiB or less into memory. `EMFILE` refuses the request and changes nothing: no index refuses commits for good, and no catalog change asks for a restart. The bench ignored it: it now fails when it cannot read `/proc/self/status`, and checks every answer and count of G4. The soft limit is **not** raised: `std` cannot do it, and it would take `unsafe` or a new dependency. The server warns when it starts with a low one. What each operation does, and how to raise the limit: [docs/ops/file-descriptors.md](../docs/ops/file-descriptors.md).
- [x] Tests in a process with a low limit (`crates/surch-api/tests/file_descriptors.rs`): 100 indices under a limit of 160, then reopened; every operation with 0, 1, 2… descriptors left, against the live state, the image of a crash and a reopen.
- [x] Unstable unit test: between its fork and its exec, a child process holds a copy of the lock of the data directory. A first fix, a lock between the tests that start a process and those that open a directory, still failed on two cores: `spawn` returns before the system has released every copy. The data directory now unlocks its file when it is closed, which holds for every copy, in the server as in the tests; the first fix is gone. Test added: 2 000 openings while processes start.
- [x] Independent review of the three commits (GO, no P0 or P1, six P2s):
  - P2-1, the same race in `tests/persistence.rs`: closed by the unlocking above, no guard needed there.
  - P2-4, done: `_source` never empties a file (it only creates one that does not exist), bytes cannot get a place without a file, and a missing file is not a failed `fsync`.
  - P2-5, done: a commit opens the directory of the index before it writes anything.
  - Gap older than M6, closed: **a commit whose `fsync` of `_source` or of a linked data file failed could succeed the next time, although the system may have dropped the bytes.** The index now refuses commits until a restart, as after a background one. The files a commit writes whole (id maps, meta, `.seg`, segments kept in memory) are not concerned: the next commit writes them again from memory. Test added, with a failed `fsync` and with a missing file.
  - P2-2, P2-3 and P2-6: under the known limits, no code.
- [x] Verification (VM, 32 cores, Rust 1.91.1, final code): `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings` pass; `surch-index`, `surch-store`, `surch-api` and `surch-demo`: 1 412 passed, 0 failed, 6 ignored. `surch-index` and `surch-api` again with two test threads, each binary on two cores: 1 283 passed, 0 failed.

Workstation, shared disk, short runs of a second or a few: trends only. Lot C, `bulk_bench-m5opus` and M6 back to back, final code, `--scale smoke`:

| scenario | Lot C | M5 | M6 | M6 / Lot C |
|---|---|---|---|---|
| G2, 50 % partial updates, ops/s | 24 445 | 39 890 | 54 963 | 2.25 |
| G2, 100 % | 20 853 | 44 809 | 53 866 | 2.58 |
| G2, 50 %, bulk p99 | 137 ms | 60 ms | 46 ms | 0.34 |
| G2, 100 %, bulk p99 | 157 ms | 60 ms | 42 ms | 0.26 |
| G3, docs/s | 46 868 | 104 899 | 111 362 | 2.38 |
| G3, bulk p99 | 63 ms | 29 ms | 24 ms | 0.38 |
| G5, server ids over explicit ids | 0.94 | 1.01 | 1.08 | |
| G6, ops/s | 485 | 116 723 | 108 601 | 224 |
| G6, `PUT` p99 | 58 ms | 0.25 ms | 0.29 ms | 0.005 |
| G6, `DELETE` p99 | 52 ms | 0.18 ms | 0.12 ms | 0.002 |

One run each: an earlier series gave G2 at 1.84 and 1.63 times Lot C, with chunks of 1 024 updates, and G3 at 2.09.

Throughput mode, 300 000 documents, 16 writers, batches of 1 000, three interleaved pairs: median 97 220 docs/s for M5, 97 525 for M6, ratio 1.00. Lot C: 25 330, one run.

G2 with 30 writers, 50 000 ids and 200 000 operations, by the number of updates a chunk may hold. The first three rows come from a binary built before the review fixes, which counts one of the two holds of a chunk; the last one counts both:

| updates per chunk | 50 %: ops/s | sequencer p99 | redone | 100 %: ops/s | sequencer p99 | redone |
|---|---|---|---|---|---|---|
| 1 024, two runs | 70 097, 76 643 | 13.6, 15.7 ms | 13 % | 61 099, 56 929 | 18.9, 37.7 ms | 24 % |
| 256, two runs | 72 824, 70 725 | 14.7, 16.8 ms | 13 % | 68 898, 50 583 | 10.5, 11.5 ms | 13 % |
| 128, two runs | 77 606, 70 914 | 10.5, 9.4 ms | 7 % | 76 474, 52 620 | 8.4, 7.3 ms | 7 % |
| 64, final code, two runs | 79 262, 84 790 | 7.9, 8.4 ms | 3 % | 83 575, 83 380 | 7.3, 6.8 ms | 4 % |

The part redone is of the updates. Lot C was not run in this shape: its binary has no option for the number of ids.

G4, 4 writers, 50 documents a batch:

| | Lot C, 20 indices | M5, 20 | M6, 20 | M6, 200 | M6, 1 000 |
|---|---|---|---|---|---|
| docs/s | 19 857 | 15 522 | 26 695 | 33 187 | 32 680 |
| memory per index after the load | 2 006 KiB | 2 119 KiB | 2 143 KiB | 1 705 KiB | 1 669 KiB |
| the same after 15 s idle | not measured | not measured | 5 745 KiB | 2 237 KiB | 1 893 KiB |
| threads before, after | 9, 18 | 9, 30 | 9, 31 | 9, 31 | 9, 31 |
| disk in use, idle | not measured | not measured | 4.0 MB | 40 MB | 200 MB |

The process takes 70 to 230 MB more once the indices are idle, that is after they published: memory goes up there, not down. The cause was found on the VM, below. Lot C could not be run with more indices: it reserves 64 MiB of disk for each.

VM, 32 vCPU PRO2-L, 30 writers, 22/12/2026. Binary `6062ede9` (M6 before the file descriptor work), one run each:

| scenario | M6 | compared with |
|---|---|---|
| HTTP, 29.4 M docs, 5 permille duplicates | 77 718 docs/s; thirds 76 210, 77 455, 79 564; 0 lost, 0 retried; p99 298 ms, max 671 ms; longest hold 4.6 ms; `_refresh` 7.0 s; 14 segments, 8 after 5.1 s; reopen 22.9 s; exact count | 80 000 docs/s: **not met** (97 %) |
| HTTP, 10 M docs, 10 permille | 81 764 docs/s; `_refresh` 2.79 s; reopen 7.9 s | M4, back to back: 82 454, 9.94 s, 9.1 s |
| G1, no policy | 38 543 docs/s; longest search 3.1 s; 7.1 GB | |
| G1, `refresh_interval: 1s` | 81 048 docs/s; longest search 1.28 s | |
| G2, 50 % and 100 % updates | 81 649 and 82 254 ops/s; sequencer p99 1.8 and 0.9 ms | Lot C: 6 764 and 6 524 |
| G3 | 149 155 docs/s | Lot C: 17 405 |
| G5, explicit and server ids | 78 260 and 86 562 docs/s | Lot C: 9 778 and 9 744 |
| G6 | 53 781 ops/s; `PUT` p99 7.3 ms | Lot C: 102 ops/s, 1 254 ms |

G4 on the same machine, 30 writers, 50 documents a batch. "Now" has the file descriptor work; its two figures at 1 000 indices are two pairs run back to back with "before":

| | Lot C, 100 indices | before, 100 | now, 100 | before, 1 000 | now, 1 000 |
|---|---|---|---|---|---|
| docs/s | 5 600 | 5 552, 5 805 | 5 350 | 4 226, 4 218 | 4 124, 4 098 |
| most files open | 111 | 311 | 116 | 3 195 | 1 056 |
| memory per index after the load | 3 077 KiB | 3 140 KiB | 3 129 KiB | 3 438 KiB | 3 361 KiB |
| memory of the process, after the load, idle | 315 MB, not measured | 321, 611 MB | 320, 608 MB | 3 445, 3 406 MB | 3 368, 3 314 MB |
| threads, before and after | 33, 66 | 33, 91 | 33, 91 | 33, 99 | 33, 99 |
| disk after the load | not measured | 27 MB | 27 MB | 297 MB | 194 MB |

- Under a limit of 1 024 files, 900 indices pass (953 open at most) and 1 000 do not fit: the bench fails there, with an error. Before, it reached the limit and reported success.
- Throughput at 1 000 indices: no difference seen beyond the noise of the machine. The two pairs of the table give 2.6 % less. Later runs, final code included, in this order: final 3 660, final 3 716, before 3 832, now 3 501, before 4 201, final 4 282 docs/s.
- Memory of idle indices: what grows is what the allocator of the bench (glibc) keeps after all the indices publish at once, not what they hold. With `MALLOC_MMAP_THRESHOLD_` and `MALLOC_TRIM_THRESHOLD_` at 128 KiB, which gives large blocks back when they are freed, the same run goes from 325 to 343 MB instead of 320 to 608; the peak, 615 MB, stays. Fewer arenas (`MALLOC_ARENA_MAX=2`) do not help. No change made: the server uses jemalloc, whose figure is not measured.

HTTP, 10 M docs, 10 permille duplicates, 30 writers, four interleaved pairs on the same machine, 0 lost everywhere. The first two runs of "after" have the file descriptor work, the last two the final code:

| | before (`6062ede9`) | after |
|---|---|---|
| docs/s | 77 977, 84 784, 80 573, 82 013; mean 81 337 | 81 107, 77 376, 81 859, 82 031; mean 80 593 |
| `_refresh`, s | 2.81, 2.91, 3.00, 2.92 | 3.15, 2.65, 3.11, 2.97 |

Gates:

- [x] G2 at 2x Lot C or more, 30 writers: 12 times.
- [x] G3 at 2x Lot C or more, 30 writers: 8.6 times.
- [x] G2 and G3, p99 under 5 s: 0.27 s at 50 % updates, 0.23 s.
- [x] Sequencer hold p99 at 8 ms or less on partial updates: 1.8 ms.
- [x] G5 at 0.95x or more: 1.11.
- [x] G6, p99 at Lot C or less, and well above 195 ops/s: 7.3 ms against 1 254, 53 781 ops/s.
- [ ] G4, memory per idle index within 64 KiB of Lot C: met right after the load (52 KiB more at 100 indices). **Not met once idle**, for the reason above; Lot C was not measured idle.
- [x] G4, threads: 91 with 100 indices, 99 with 1 000.
- [x] No loss of throughput at 10 M: 0.99 of M4, one pair; 0.99 across the file descriptor work, four pairs. M5 was not run back to back.
- [ ] 80 000 docs/s at 29.4 M docs: 77 718.
- [ ] M5 gate, `_refresh` after 10 M docs in 3 s or less: **at the limit**. 2.65 to 3.15 s over nine runs, two of them above 3 s, both after the file descriptor work.

Known limits:

- Updates of a small set of hot ids are often done again under the sequencer: up to 6 022 of 10 000 on 2 000 ids, before chunks were cut to 64 updates.
- The memory budget counts postings only, not columns, id maps nor history. Past it, each batch looks at every index once (review P2-5): to measure with many indices and a small budget.
- With `refresh_interval: -1` an idle index keeps its pending writes in memory.
- A block of `_source` whose write failed is written again further on, and leaves a hole in `source.dat` that nothing reads (review P2-3, found again by the review of the file descriptors).
- A scrape of Prometheus computes the memory gauges and reads every document of the indices written since (review P2-6): on a large index it may time out.
- Dropping the last handle of a state may block its thread for the length of a seal or of an `fsync`.
- When the disk refuses the file of a seal, its bytes stay in memory for the life of the segment, with no bound, no gauge, and one warning per refused write (review P2-2).
- A write that fails in a shared file of small segments leaves a hole in it, 4 MiB per file at most (review P2-6).
- A shared file of small segments goes away with its last segment: a small segment may hold up to 4 MiB of disk.
- After a failed merge an index refuses commits until the merge is tried again, 60 s at most, even when only its output could not be written.
- An index whose merge waits for a long thread, behind the long merges of others, piles up small segments meanwhile.

### Full-scale run commands (32-core host, disk budget < 25 GB)

Release build (keep `$PWD/target/release/bulk_bench`):

```bash
mkdir -p .tmp/m0-data
RUSTUP_TOOLCHAIN=1.91.1 CARGO_TARGET_DIR=$PWD/target TMPDIR=$PWD/.tmp \
  cargo build --release -p surch-api --bin bulk_bench
```

Common production environment for all runs:

```bash
export SURCH_POSTINGS_DISK=1
export SURCH_PREFIX_DISK=1
export SURCH_IDMAP_DISK=1
export SURCH_SOURCE_COMPRESS=1
export SURCH_DENSIFY_BUDGET_DOCS=1000000
export SURCH_FLUSH_BUDGET_BYTES=268435456
export SURCH_MERGE_MAX_DOCS=7000000
export SURCH_MERGE_FANIN=8
export SURCH_ELASTIC_PRODUCT_COMPAT=1
```

Spike sub-benches S1–S6: the throwaway `ingest_spike` binary is no longer in the tree. To run them again, check out commit `254f226`, which holds it, in a separate worktree, build `--bin ingest_spike` there, and run one sub-bench per process with the environment above: `ingest_spike --scale full --sub S1 --data-dir .tmp/m0-data` (S1 to S6, with `--disk 1` for S3, S4 and S6). S4 writes about 2.1 GB of temporary segments and removes them on exit.

Lot C `bulk_bench` baselines (throughput + G1–G6 + HTTP client-timeout harness; delete `.tmp/m0-data` between runs if disk is tight; total peak disk < 5 GB per command):

```bash
# Throughput baseline (1/8/30 writers, 0/5/10 permille dup, 2M docs)
/usr/bin/time -v ./target/release/bulk_bench --mode throughput --mapping dataprep \
  --docs 2000000 --writers 1,8,30 --dup-permille 0,5,10 --data-dir .tmp/m0-data

# Generic matrix G1-G6 (one process per mode for clean VmHWM)
for mode in g1 g2 g3 g4 g5 g6; do
  /usr/bin/time -v ./target/release/bulk_bench --mode "$mode" --scale full \
    --mapping dataprep --data-dir .tmp/m0-data
done

# Real-HTTP client-timeout harness (10 s timeout, max_tries 3, 30 writers)
/usr/bin/time -v ./target/release/bulk_bench --mode http-timeout --scale full \
  --mapping dataprep --docs 2000000 --writers 30 --dup-permille 10 \
  --timeout-ms 10000 --max-tries 3 --data-dir .tmp/m0-data
```

### M0 smoke results (3-vCPU local host — smoke only, NOT gates)

Env: `SURCH_POSTINGS_DISK=1 SURCH_PREFIX_DISK=1 SURCH_IDMAP_DISK=1 SURCH_SOURCE_COMPRESS=1 SURCH_DENSIFY_BUDGET_DOCS=1000000 SURCH_FLUSH_BUDGET_BYTES=268435456 SURCH_MERGE_MAX_DOCS=7000000 SURCH_MERGE_FANIN=8 SURCH_ELASTIC_PRODUCT_COMPAT=1`. (`systemd-run --user --scope` unavailable in this environment; all other cargo guardrails applied.)

- **S1** (`ops=10000`, batch 500):
  - `10k` preload: 1t `0.278 us/doc` (no pre-res) vs `0.232 us/doc` (pre-res); 4t `0.434` vs `0.246 us/doc`.
  - `50k` preload: 1t `0.409` vs `0.299 us/doc`; 4t `0.517` vs `0.261 us/doc` (batch hold p50 `985 us -> 321 us`).
- **S2** (`docs=20000`, batch 500): P=1 `81,415 docs/s` (dup `1.000`), P=2 `123,747` (`1.104`), P=4 `274,926` (`1.308`), P=8 `439,506` (`1.662`).
- **S3** (`16 MiB`, disk=1): P=1 `19,000 docs`, `68,845 docs/s` (`0.276 s`); P=4 `16,000 docs`, `296,659 docs/s` (`0.054 s`, dup `1.381`).
- **S4** (disk=1, scaled): `fanin8_gen` `16,000 docs`, `225,854 docs/s` (`0.071 s`); `cap_7m` scaled `40,000 docs`, `278,429 docs/s` (`0.144 s`).
- **S5** (`50k` base + `5k` tranche): `hash` `0.1348 s` (extra RSS `100 KiB`); `uuid` `0.1311 s` (extra RSS `0 KiB`).
- **S6** (`20,000 docs`, `16 MiB` flush budget, `slots=1` on 3 vCPU): 1w `24,431 docs/s` (`44.0 CPU-s/1M`, `1.07` cores); 4w `36,199 docs/s` (`41.5 CPU-s/1M`, `1.50` cores, `seq_hold p99=1.90 ms`).
- **G1–G6 & `http-timeout` (`--scale smoke`)**:
  - `G1` (2w + 2s + stats, 20k): bulk `9,810 docs/s`, search `1,845 qps` (p50 `0.007 ms`, p99 `32.3 ms`, max `165.2 ms`), exact count `19,805`.
  - `G2` (2k fixed id set, 10k ops, 4w): 50% partial `18,941 docs/s` (p99 `195.7 ms`, rebld `0`); 100% partial `19,279 docs/s` (p99 `159.3 ms`, rebld `0`).
  - `G3` (10k seed + 10k 50% delete/index, 4w): `47,358 docs/s` (p99 `73.5 ms`, segs `1`, exact count `10,000`).
  - `G4` (20 indices x 4 x 50 docs): `12,077 docs/s` (p99 `8.3 ms`, threads `11 -> 11`).
  - `G5` (10k docs, 4w): explicit `29,686 docs/s` vs auto-id `27,071 docs/s` (`0.91x`).
  - `G6` (8 clients, 1,600 ops): `282 ops/s`, PUT p50/p99 `16.0/29.4 ms`, GET `0.055/9.4 ms`, DELETE `8.7/23.3 ms`.
  - `http-timeout` (10k docs, 4w, 10 s timeout, max_tries 3): `27,605 docs/s`, p99 `114.7 ms`, retried `0`, lost `0`, refresh `0.278 s`, exact count `9,905` (**PASS**).
