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

## Merge status

- `bulk-lot-b` (based on `bulk-lot1` at `f98b38d`): pending review and merge (not pushed).
