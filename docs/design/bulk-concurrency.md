# Design review — concurrent `_bulk` ingestion (Carbon design vs code at `f7de555`)

Reviewer: read-only design review. Base: `main` = `f7de5558efcd035bb884f60f32fe8ace5db37e74`.
Inputs read: `.remote/bulk-concurrency-design-prompt.md` (incl. the perf profile appended
after Carbon ran), `.remote/bulk-concurrency-design.md` (Carbon), and the live code in
`crates/surch-api/src/{bulk,state,state_write_history,state_doc_values,stats,metrics,search_executor}.rs`,
`crates/surch-index/src/{document_index,postings,live_docs}.rs` (+ `document_index/{segment_list,persist}.rs`),
`crates/surch-analysis/src/char_filter.rs`. No tracked file was modified; no build was run.

Field facts used as given: 30 writers, `_bulk` 500 with explicit `_id` (`op_type` index),
10 s client timeout, 3 tries, 32 vCPU; Surch ~130 sub-chunks in 8 min (~135 docs/s),
retries still rare, process ~100–117 % CPU in `top`; sequential loader ~12 000 docs/s.
Profile (30 s, 13 000 samples): `memcmp` 9.2 %, `StandardTokenizer::tokenize` 6.4 %,
regex PikeVM `which_overlapping` 5.5 %, `memset` 2.3 %, `small_sort_network` 2.3 %;
2 threads at 49 %/39 %, 32 at ~13.5 % (~4.6 cores total).

## 1. Claim-by-claim verification of the Carbon root-cause analysis

Verdicts: **CONFIRMED** = code shows it as stated; **WRONG** = code contradicts it;
**UNVERIFIED** = plausible but not decidable from the code/evidence available.

| # | Carbon claim (§1.1 unless noted) | Verdict | Code evidence |
|---|---|---|---|
| 1 | Handlers run synchronously on Tokio workers, no `spawn_blocking` | CONFIRMED | [bulk.rs:155](/home/antoinefa/src/surch/crates/surch-api/src/bulk.rs:155), [bulk.rs:168](/home/antoinefa/src/surch/crates/surch-api/src/bulk.rs:168); zero `spawn_blocking` in `bulk.rs`/`state.rs` |
| 2 | 30 workers park on `Mutex<()>` + `RwLock` in `catalog_write()` | WRONG (half) | The catalog gate is dropped on return; only the store write guard is held (§1.1 below) |
| 3 | Global write lock held for the whole batch incl. analysis | CONFIRMED | [state.rs:7703](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:7703) to [state.rs:7909](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:7909) |
| 4 | Any reader holding `Arc<DocumentIndex>` forces `make_mut` clone or `get_mut` panic per batch | WRONG as stated | Regular search never clones the `Arc`; see §1.2 |
| 5 | `write_store_for` unconditionally materializes prefix postings | WRONG | Guarded by `prefix_postings_on_disk()` ([state.rs:7353](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:7353)) |
| 6 | `bring_id_maps_to_heap` hammers a lock / faults mmaps per batch | WRONG (steady state) | Cheap heap check + early return ([state.rs:7289](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:7289)) |
| 7 | Triple JSON round-trip under the lock | CONFIRMED, understated | Parse → clone → `to_vec` → `pread` → re-parse; see §1.3 |
| 8 | Only the 500 docs of one batch are parallel; merge + surroundings serial | CONFIRMED | Two rayon phases + serial `merge_analyzed` (§1.4) |
| 9 | `invalidate_search_cache` / probes cause per-batch FST materializations | UNVERIFIED for this run | Mechanism exists only via search/`_surch/stats`; see §1.5 |
| 10 | One duplicate `_id` per batch ⇒ single-threaded O(N) `rebuild_index()` | CONFIRMED mechanism; WRONG as primary cause | [state.rs:7879](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:7879), [state.rs:3735](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3735); §1.6 |
| 11 | `SURCH_FLUSH_BUDGET_BYTES` defaults to ~128–256 MiB when unset (§2.2, Lot 3) | WRONG | Both budgets default to *disabled*; see §1.7 |
| 12 | `forward_dirty` may be a `BTreeMap` with 1 M entries (Risk 2) | WRONG | `HashMap<Arc<str>, u32>` ([state.rs:3098](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3098)) |
| 13 | `elasticsearch-py` retries HTTP 429 automatically (Lot 2/§2d) | WRONG (verified 2026-12-22, lot L71) | The dataprep pins `elasticsearch==7.17.7`: `retry_on_status=(502, 503, 504)` and `helpers.bulk` has `max_retries=0`, so an HTTP 429 raises `TransportError`, which the bulk loop of `recipes.py` gives up at once (the sub-chunk is lost). A 429 on the *items* of a 200 raises `BulkIndexError`, which the loop retries up to `max_tries` when it names `es_rejected_execution_exception`. Rejections must use the item form |
| 14 | Overwrite = tombstone + new `doc_id` mirrors existing delete-then-insert (§2.3) | CONFIRMED direction | Deleted `doc_id`s are never reused ([state.rs:3596](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3596)); but reader audit is larger than Carbon states (§1.8) |

### 1.1 The lock that is actually held (claim 2)

`catalog_write()` ([state.rs:7003](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:7003)) binds the catalog
mutex guard to a local `_gate` and returns a `StoreWrite` that contains only the
`RwLock<MemoryStore>` write guard and a `&ScrollTable`
([state.rs:1820](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:1820)). The `_gate` is therefore released
when `catalog_write` returns: it only orders acquisition (catalog → store), it does not
serialize batches. The single futex 30 writers queue on is `store.write()`
(writer-preferring `std::sync::RwLock`), held from
[state.rs:7703](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:7703) to the explicit `drop(store)` at
[state.rs:7909](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:7909), covering `resolve_uid`,
`upsert_document_deferred`, and `append_to_index`/`rebuild_index`
([state.rs:7896](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:7896)). `invalidate_search_cache` runs
*after* the drop ([state.rs:7910](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:7910)).

Two corrections to Carbon's picture follow. First, searches already execute on dedicated
blocking threads (`search_executor.rs`, FIFO admission + worker pool), not on Tokio
workers; what the 30 parked Tokio workers starve is the HTTP plane (accepts, body reads,
response flushes, health endpoints), while search workers block separately on
`store.read()`. The starvation claim stands for bulk I/O, and `search_executor` is the
in-repo precedent to copy for bulk. Second, work *outside* the write lock already exists
and Carbon under-counts its cost: `parse_bulk_ndjson`
([bulk.rs:747](/home/antoinefa/src/surch/crates/surch-api/src/bulk.rs:747)) and `prepare_bulk_items`
([bulk.rs:341](/home/antoinefa/src/surch/crates/surch-api/src/bulk.rs:341)) run on the Tokio worker before the
lock, and `prepare` takes `store.read()` once **per item** via `resolve_write_target`
([bulk.rs:527](/home/antoinefa/src/surch/crates/surch-api/src/bulk.rs:527) →
[state.rs:8426](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:8426)) — 500 read acquisitions per bulk,
each queued behind a writer-preferring lock. Cheap individually, but it stretches the
pre-lock phase under contention and is trivially hoistable (resolve once per distinct
target index per body).

### 1.2 The `Arc::get_mut(...).expect("private writer")` panic path (claim 4) — WRONG as a dataprep cause

The `expect` sites are real: `rebuild_index`
([state.rs:3762](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3762),
[state.rs:3776](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3776)), `append_to_index`
([state.rs:3868](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3868),
[state.rs:3881](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3881)), `finalize_terms_for_refresh`
([state.rs:3970](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3970)), `ensure_terms_ready`
([state.rs:7456](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:7456)), `scroll_snapshot`
([state.rs:6801](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:6801)). Carbon's mechanism — "any
concurrent search/scroll/stats holds an `Arc` clone, so `strong_count > 1` while
`terms_finalized == false && !active_segment_shared()`, so the guard is skipped and
`get_mut` panics, or `make_mut` deep-clones every batch" — does not hold:

- Regular search never clones `Arc<DocumentIndex>`. `with_search_reader`
  ([state.rs:10401](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:10401)) borrows `&InMemoryIndex`
  under `store.read()` for the whole query. The search cache stores response `Vec<u8>`s,
  no index handle ([state.rs:1779](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:1779)).
- The only clones are in `scroll_snapshot`
  ([state.rs:6788](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:6788),
  [state.rs:6812](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:6812)). The fast path there requires
  `terms_finalized == true`, which is exactly the first disjunct of the `append_to_index`
  guard ([state.rs:3810](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3810)), so the next append
  detaches via `Arc::make_mut` before any `get_mut`. The other path wraps
  `scroll_reader()` — a *cloned* `DocumentIndex` value
  ([document_index.rs:3708](/home/antoinefa/src/surch/crates/surch-index/src/document_index.rs:3708)) — in a
  fresh `Arc`, so the writer's outer `strong_count` stays 1; sharing is at
  `Arc<Segment>` level and is caught by `active_segment_shared()`
  ([document_index.rs:3721](/home/antoinefa/src/surch/crates/surch-index/src/document_index.rs:3721)).
  `rebuild_index` likewise calls `Arc::make_mut(...).clear()` first
  ([state.rs:3742](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3742)). I could not construct a
  reachable panic from the code: `strong_count > 1` implies `terms_finalized` or
  segment-sharing, and every `get_mut` is either preceded by `make_mut` or guarded by
  `terms_dirty`/`terms_finalized` checks. It remains fragile style (a panic becomes a
  500 via the router panic layer), worth a debug assertion + test, not a redesign driver.
- Even when `make_mut` fires, it is **once per scroll pin, not per batch**: after
  detaching, the writer is sole owner again and `resume_after_scroll`
  ([document_index.rs:3727](/home/antoinefa/src/surch/crates/surch-index/src/document_index.rs:3727)) appends
  beside the pinned segments. The clone itself is mostly `Arc` bumps
  (`SegmentList::clone` clones `Vec<Arc<Segment>>` and resets the fuzzy cache,
  `segment_list.rs`); the one deep component is `PostingsBuilder::clone`
  ([postings.rs:1096](/home/antoinefa/src/surch/crates/surch-index/src/postings.rs:1096)), and
  `scroll_reader()` takes the builder out before cloning precisely to avoid copying it.
- The dataprep opens no scrolls and (per field notes) runs no searches, so
  `strong_count == 1` throughout the incident run. This trap cannot explain fresh-id
  slowness. Carbon's §4.1 counter for it is still cheap insurance (see §4).

`write_store_for` (claim 5) only calls `materialize_prefix_postings` when
`prefix_postings_on_disk()` is true (reopen under `SURCH_PREFIX_DISK=1`); in steady
state it is one `get_mut` probe per target index. `bring_id_maps_to_heap` (claim 6)
early-returns after two `store.read()` probes when the maps are heap-resident
([state.rs:7292](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:7292)); its static `ONE_AT_A_TIME`
mutex and disk read-back only run on the first write after a disk-backed reopen.

### 1.3 The "triple JSON round-trip" (claim 7) — CONFIRMED, and worse than stated

Per fresh doc today:

1. `parse_bulk_ndjson` parses the source line into `serde_json::Value`
   ([bulk.rs:747](/home/antoinefa/src/surch/crates/surch-api/src/bulk.rs:747)) — outside the lock, on Tokio.
2. `dispatch_bulk_request` **deep-clones** that `Value` into `DocumentWriteOperation`
   ([bulk.rs:493](/home/antoinefa/src/surch/crates/surch-api/src/bulk.rs:493)–[bulk.rs:504](/home/antoinefa/src/surch/crates/surch-api/src/bulk.rs:504),
   `source.clone()`). Carbon missed this clone; it exists because
   `apply_bulk_operations` borrows `&[BulkItemParseResult]`.
3. Under the lock, `upsert_document_deferred` walks the `Value` for
   `ensure_fields`, re-serializes with `serde_json::to_vec`, and appends to
   `source.dat` ([state.rs:3581](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3581)–[state.rs:3584](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3584)).
4. Still under the lock, `append_to_index` resolves the blob it just wrote, `pread`s it
   back (`read_on_disk_bytes`, [state.rs:1402](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:1402))
   and re-parses it into a fresh `Value` (`parse_source_blob`,
   [state.rs:1458](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:1458)) inside
   `par_iter` ([state.rs:3840](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3840)), only to extract
   `Vec<(String, String)>` via `indexed_fields_for_document`
   ([state.rs:6728](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:6728)) and classify value kinds.

Two Carbon details are wrong. There is **no fsync per doc**: `append` is a `pwrite`
into a preallocated segment ([state.rs:872](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:872),
`store_source_bytes`); fsync happens at persist/`_refresh`. And the codec-block decode
only applies when source compression is enabled (`source_write_mode`,
[state.rs:854](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:854)): the default is `Raw`, so step 4 is
a page-cache-hot `pread` plus a full JSON parse. The cost is CPU (parse + allocs), not
disk. Note `upsert_document_deferred` takes `source: Value` by value but only ever
reads it — changing it to `&Value` (two call sites:
[state.rs:3463](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3463),
[state.rs:7876](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:7876)) is what makes the
round-trip removable without restructuring.

### 1.4 Parallelism shape (claim 8) — CONFIRMED, with one addition

There are **two** rayon phases per batch, both under the write lock, separated by
serial work: `append_to_index`'s `par_iter` (blob read + parse + field extraction +
kind classify, [state.rs:3840](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3840)), then
`add_documents_with_mapping_deferred`'s `into_par_iter` over `analyze_document`
([document_index.rs:2889](/home/antoinefa/src/surch/crates/surch-index/src/document_index.rs:2889),
[tokenize/char-filter/prefix fan-out at document_index.rs:5510](/home/antoinefa/src/surch/crates/surch-index/src/document_index.rs:5510)),
then a strictly serial `merge_analyzed` loop
([document_index.rs:2892](/home/antoinefa/src/surch/crates/surch-index/src/document_index.rs:2892) →
[document_index.rs:4401](/home/antoinefa/src/surch/crates/surch-index/src/document_index.rs:4401)): per term one
`PostingsBuilder::add` ([postings.rs:1136](/home/antoinefa/src/surch/crates/surch-index/src/postings.rs:1136)),
i.e. two `BTreeMap<String, …>` lookups (field, then term) on one thread. Serial per-doc
work around it: `resolve_uid` (`HashMap` + FST + `HashSet`,
[state.rs:3482](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3482)), `ensure_fields` + `to_vec` +
`store_source_bytes`, `WriteHistory` update, the `value_kinds` merge loop, and the two
budget checks. No custom rayon pool exists (no `ThreadPoolBuilder` anywhere under
`crates/`), so the global pool sizes itself to 32 — matching the 32 threads at ~13.5 %
in the profile. Carbon's "tokenizing 500 docs takes ~2–5 ms" is UNVERIFIED (no
measurement; the profile says analysis is a first-order CPU consumer, §2).

The `value_kinds` clone the brief suspected is a non-issue: `FieldValueKinds` is a
`BTreeMap<String, u8>` over field names
([state_doc_values.rs:49](/home/antoinefa/src/surch/crates/surch-api/src/state_doc_values.rs:49)), cloned once
per batch at [state.rs:3853](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3853). Negligible.

### 1.5 `refresh`/probe collisions (claim 9) — mechanism narrower than Carbon states

`invalidate_search_cache` ([state.rs:6991](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:6991)) is a
single `HashMap::remove` after the store lock drops; with no searches the cache is
empty and it costs nothing. `ensure_terms_ready`
([state.rs:7434](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:7434)) runs on `?refresh=true`
([bulk.rs:253](/home/antoinefa/src/surch/crates/surch-api/src/bulk.rs:253); `wait_for` is folded to `true` at
[write_validation.rs:105](/home/antoinefa/src/surch/crates/surch-api/src/write_validation.rs:105)) and at
search entry — not on plain bulks, and plain `_count`/`document_count` only reads
`live_count` ([state.rs:8573](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:8573)). The Prometheus
handler does not refresh per-index gauges
([metrics.rs:64](/home/antoinefa/src/surch/crates/surch-api/src/metrics.rs:64)).

One real trap remains, conditional on someone polling during ingest:
`GET /_surch/stats` ([stats.rs:620](/home/antoinefa/src/surch/crates/surch-api/src/stats.rs:620)) calls
`index_memory_usage`, which calls `ensure_terms_ready`
([state.rs:10524](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:10524)), whose materialization goes
through `prepare_terms` — `postings_builder.clone().build(…)`
([document_index.rs:2948](/home/antoinefa/src/surch/crates/surch-index/src/document_index.rs:2948)): an
O(cumulative terms) deep clone plus FST build, installed under the store **write**
lock. (The `_refresh` path avoids the clone via `mem::replace`,
[document_index.rs:2423](/home/antoinefa/src/surch/crates/surch-index/src/document_index.rs:2423).) A stats
poll every few seconds would repeatedly stall all 30 writers for an O(N) build. Whether
anything polled it during the incident is UNVERIFIED — settle it from access logs /
`terms_build_count` deltas (§4), not by redesign.

### 1.6 Rebuild on overwrite/delete (claim 10) — real time bomb, not the observed primary cost

Mechanism CONFIRMED: any `Updated`
([state.rs:7879](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:7879)) or successful batch `Delete`
([state.rs:7785](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:7785)) sets `needs_full_rebuild`, and
`rebuild_index` ([state.rs:3735](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3735)) replays
`0..next_doc_id` — blob resolve + JSON parse + field extraction **single-threaded** —
accumulating every live doc's fields in RAM (flushed in 4096-doc chunks only when a
scroll pins the index), then one deferred add (whose tokenization *is* parallel).
Single-doc paths rebuild too: `upsert_document` on update
([state.rs:3463](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3463)), `delete_document`
([state.rs:3615](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3615)), `set_mapping`
([state.rs:4481](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:4481)).

But Carbon §1.1.7 promotes this to the primary explanation ("matching the observed
signature almost to the millisecond"), which contradicts the brief's own 02:01Z update:
explicit fresh `_id`s, retries rare, yet fresh batches still take seconds. The
INSEE-duplicate-across-files story is UNVERIFIED (no dataset evidence in the repo). The
honest statement is disjunctive (§2): pure lock serialization predicts single-writer
aggregate throughput (~12 000 docs/s), not ~135 docs/s, so *something* superlinear —
rebuilds firing, stats-triggered materializations, or budget seals — must also be
present, and only counters can say which. Carbon's Lot 0 gets this right; its §1.1.7
certainty does not.

### 1.7 Budget defaults (claim 11) — WRONG, and it matters for Carbon's memory math

`flush_budget_bytes()`
([document_index.rs:1083](/home/antoinefa/src/surch/crates/surch-index/src/document_index.rs:1083)) and
`densify_budget_docs()`
([state.rs:3231](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3231)) both return `None` when the env
var is unset/empty/`0`/unparseable — by design (S1/C1 reversibility flags).
`maybe_flush_by_budget` ([document_index.rs:2738](/home/antoinefa/src/surch/crates/surch-index/src/document_index.rs:2738))
and `maybe_densify_by_budget`
([state.rs:3926](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3926)) are then no-ops: mono-segment
forever, `PostingsBuilder` and the id-map overlay grow with the whole corpus (overlay
alone ~5.4 GiB at 28.9 M per the audited estimate at
[state.rs:3995](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3995)). There is no "128–256 MiB if
currently unset". Bench/prod-like scripts in this repo *do* set
`SURCH_FLUSH_BUDGET_BYTES=268435456` and `SURCH_DENSIFY_BUDGET_DOCS=1000000`
(`deploy/bench-local/*.sh`, `docs/ops/persistence.md`); whether the candidate image in
the incident carried them is UNVERIFIED from code and must be checked in the deployment
env before any lot assumes it (§4, item 0). Note the flip side Carbon's Risk 3 gets
right: *with* budgets set, the seal/densify runs synchronously inside one batch's lock
hold ([state.rs:3881](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3881),
[state.rs:3888](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3888)) — a periodic latency spike,
though at 90 k docs neither budget (256 MiB / 1 M docs) has fired yet, so it cannot
explain the incident's early slowness either.

### 1.8 What Carbon's tombstone lot underestimates (claim 14)

The substrate is friendlier than Carbon assumes in one way and harder in another.
Friendlier: a per-segment presence bitset already exists (`LiveDocsBitset`,
[document_index.rs:112](/home/antoinefa/src/surch/crates/surch-index/src/document_index.rs:112) — `insert` /
`contains` / `count` / `clear`, but **no `remove`**), it is already persisted inside
`seg-<id>.seg` (see `document_index/persist.rs` module doc), hydration already filters
by liveness (`is_live_document`,
[state.rs:3540](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3540), used at
[state.rs:5786](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:5786)), and `_count` reads the
API-side `live_count`, not postings. Carbon's new `tombstones.bin` file is therefore
unnecessary. (`crates/surch-index/src/live_docs.rs` is a separate, unused `LiveDocs`
type — do not build on it.)

Harder: today **every** postings consumer may assume "postings never reference a dead
doc" because rebuild guarantees it — e.g. `doc_value_frequencies` states it outright
([state.rs:6248](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:6248)) and is gated by
`index_covers_live_documents()` (index `live_doc_count` == API `live_count`). A
tombstone design must audit, at minimum: candidate generation and `total_hits`,
BM25 statistics (`df`, doc count, avg doc len — stale terms pollute all three),
`TermScoringView` borrows (raw posting slices, no liveness filter), prefix postings
(global `Arc<PrefixMap>` + frozen scroll layers on `DocumentIndex`, not per-segment;
`prefix_postings_count` would overcount), sub-field columns (partially self-filtering
via `uid_for_doc_id`, but sort/agg readers keyed by `doc_id` need checks), field-length
stats, fuzzy unions over segment dictionaries, and merge (`merge_live_docs`,
[document_index.rs:5450](/home/antoinefa/src/surch/crates/surch-index/src/document_index.rs:5450), already
recomputes liveness — good). It must also handle the segment-ownership cases:
clearing a bit in the *active* segment is O(1) via `segment_mut`
([document_index.rs:2317](/home/antoinefa/src/surch/crates/surch-index/src/document_index.rs:2317)); clearing
one in a *sealed/scroll-shared* segment via `Arc::make_mut` deep-clones that segment
(terms + stats + columns) — O(segment) per overwrite, unacceptable on the retry path.
And `WriteHistory` is keyed by `doc_id`
([state_write_history.rs:223](/home/antoinefa/src/surch/crates/surch-api/src/state_write_history.rs:223),
[state_write_history.rs:248](/home/antoinefa/src/surch/crates/surch-api/src/state_write_history.rs:248)):
minting a new `doc_id` needs an explicit carry-over (`version+1`, fresh `seq_no`,
revised-arena entry on the new id, `release_insert` on the old) — Carbon's
`record_overwrite` name-checks this but the insert-step bookkeeping
(`seq_no == doc_id + offset` for version-1 docs) makes it more than a one-liner.
Finally, densify: an overwrite of a densified doc puts the old id in
`deleted_since_dense`, which forces `densify_full` (O(N)) over `densify_append_only`
at the next densify ([state.rs:4096](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:4096)). That is
once per refresh-window, not per batch — acceptable, but the lot must say so and gate
it. None of this kills the direction; it kills Carbon's "Lot 1" sizing.

## 2. Where per-batch time actually goes (profile ranking)

Read the profile against the lock structure. Per batch, wall time under the write lock
is `S + P/32`, where `P` is the two rayon phases and `S` is everything serial
(prepare-clones excluded — they run before the lock but on the Tokio worker). With 30
writers queued, aggregate throughput is `500 / (S + P/32)` docs/s regardless of writer
count; extra writers only lengthen each client's observed latency (queueing), which is
what trips the 10 s timeout.

| Rank | Where | Profile / code signal | Serial or parallel today |
|---|---|---|---|
| 1 | Serial merge into `PostingsBuilder` (`BTreeMap` term inserts) | `memcmp` 9.2 % (no stacks — attribution inferred, §4 must confirm); [document_index.rs:4401](/home/antoinefa/src/surch/crates/surch-index/src/document_index.rs:4401) | Serial, under lock |
| 2 | Analysis: standard tokenizer + Unicode word bounds | 6.4 % + `UWordBounds` share; [document_index.rs:5510](/home/antoinefa/src/surch/crates/surch-index/src/document_index.rs:5510) | Parallel, but under lock |
| 3 | `pattern_replace` char filter on PikeVM (`captures_iter`) | 5.5 %; [char_filter.rs:371](/home/antoinefa/src/surch/crates/surch-analysis/src/char_filter.rs:371) | Parallel, but under lock; wrong regex engine path |
| 4 | JSON serialize + `pread` + re-parse (second rayon phase) | Not separately symbolized; 500 × (`to_vec` + parse) per batch (§1.3) | To_vec serial; re-parse parallel, under lock |
| 5 | NDJSON parse + per-item `Value` clone + per-item target resolve | 2 hot threads (49 %/39 %) are consistent with lock-holder + Tokio parse | Serial per request, parallel *across* requests only until Tokio workers park |
| 6 | Small-vector sorts (postings/term housekeeping) | `small_sort_network` 2.3 % | Mixed |

Threads tell the same story: 32 rayon workers at ~13.5 % each are *starved*, not
saturated — each batch feeds them two short 500-doc bursts gated by serial sections
before, between, and after, and only one batch's bursts run at a time because the lock
is held across them. ~4.6 cores total on a 32-vCPU box is the signature of
Amdahl-limited intra-batch parallelism, exactly as the brief suspected. Moving the two
parallel phases *outside* the lock converts the same CPU work into cross-request
parallelism: 30 batches' analysis then overlaps on the shared pool while commits stay
serial.

**The gap neither Carbon nor the brief closes.** Single-writer 12 000 docs/s = 24
batches/s ≈ 42 ms/batch. Lock serialization alone therefore predicts ~12 000 docs/s
aggregate at 30 writers (with ~1.25 s queueing latency — uncomfortable, no timeouts).
Observed: ~0.27 batches/s. That ~90× service-rate collapse needs a superlinear term.
Code-admissible candidates, in order: (a) `rebuild_index` firing more often than the
field notes assume (any cross-writer `_id` collision suffices; each firing is O(N)
with a single-threaded replay — also the only candidate that naturally pins the
process at ~100 % CPU in `top`); (b) `prepare_terms` clone+builds triggered by
searches or `/_surch/stats` polls (§1.5); (c) budget seal/densify spikes growing with
N (§1.7 — but not before ~90 k docs at bench budgets). The sequential-loader
comparability (same mapping/analyzer?) is itself UNVERIFIED. **No lot below should be
sized until §4's counters separate (a)/(b)/(c) from the Amdahl floor.** If (a) turns
out dominant, Lot 3 (tombstones) jumps the queue; if not, Lots 1–2 unblock dataprep
and Lot 3 follows as retry hardening. The ordering in §3 assumes the field notes
(fresh ids, rare retries) are right, and states the swap condition explicitly.

### Quick wins (low risk, exact locations)

| Win | Location | Why it is safe / what it saves |
|---|---|---|
| `captures_iter` → `find_iter` fast path when replacement has no group reference | [char_filter.rs:371](/home/antoinefa/src/surch/crates/surch-analysis/src/char_filter.rs:371)–[char_filter.rs:399](/home/antoinefa/src/surch/crates/surch-analysis/src/char_filter.rs:399) | `find_iter` yields identical whole-match spans; `expand` is only needed when the translated replacement references a group. The deces filter (`[^\p{L}\d]` → `" "`) takes the DFA path and drops the 5.5 % PikeVM. Keep `OffsetCorrection` arithmetic byte-identical; detect "has group ref" once at construction (translated replacement contains an unescaped `$` group expansion). Existing offset tests in the same file pin parity. |
| Kill the re-parse: extract fields/kinds from the `Value` already in hand | [state.rs:3548](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3548) (`&Value` signature), [state.rs:3805](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3805) (take pre-extracted docs) | Removes 500 × (`pread` + JSON parse + alloc) per batch and one rayon phase boundary. Ordering constraint: `ensure_fields` for doc *k* must precede its extraction; later docs' new fields cannot affect earlier docs' extraction (field absent ⇒ no values). `analyze_document` still runs later against the final batch mapping, as today. |
| Stop cloning every source `Value` in dispatch | [bulk.rs:493](/home/antoinefa/src/surch/crates/surch-api/src/bulk.rs:493)–[bulk.rs:504](/home/antoinefa/src/surch/crates/surch-api/src/bulk.rs:504) | Thread owned `Vec<BulkItemParseResult>` through `apply_bulk_operations`/`prepare_bulk_items` and move sources out. One deep `Value` clone saved per doc. |
| Resolve write target once per distinct index per body | [bulk.rs:527](/home/antoinefa/src/surch/crates/surch-api/src/bulk.rs:527) | Replaces 500 `store.read()` acquisitions with ≤ #indices (1 for dataprep). Same per-item errors. |
| `spawn_blocking` for the bulk apply | [bulk.rs:155](/home/antoinefa/src/surch/crates/surch-api/src/bulk.rs:155), [bulk.rs:168](/home/antoinefa/src/surch/crates/surch-api/src/bulk.rs:168) | `AppState: Clone` (all-`Arc`, [state.rs:1730](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:1730)) and owned operations move into the closure. Frees Tokio workers to accept/read/respond; does not by itself speed batches — pair with the wins above. |
| Do **not** chase: `value_kinds` clone, `bring_id_maps_to_heap`, `invalidate_search_cache` | §1.4, §1.1, §1.5 | Measured-by-construction negligible on this path. Carbon's `is_on_heap` flag (Lot 2) is unnecessary. |

`spawn_blocking` caveat: Tokio's blocking pool defaults to 512 threads. Thirty parked
bulk tasks are fine; unbounded queueing still ends in client timeouts under true
overload. That is acceptable for Lot 1 (goal: healthy I/O plane + faster service rate);
admission control belongs to Lot 4 and must *queue*, not reject, until the dataprep's
429 behavior is verified in its own source (claim 13).

## 3. Amended design — minimal ordered lots

Compared to Carbon: directions (a) tombstones, (b) prepare-outside-lock, (d)
off-Tokio bulk pool are kept; direction (c) per-index/catalog rewrite with lock-free
published snapshots and true-NRT visibility is **deferred** (Lot 4, gated on
measurement), because it is the largest change, it silently changes visibility
semantics (today a search after a bulk sees the writes via `ensure_terms_ready`;
Carbon's NRT snapshot would hide them until refresh — existing `bulk_router_*`
contracts break), and nothing in the profile requires it to unblock dataprep. Group
commit/coalescing, `tombstones.bin`, paged COW bitmaps, and 429-first admission are
dropped as specified (reasons per lot). Ordering puts fresh-path throughput first,
because that is the observed blocker; tombstones (retry idempotence) is Lot 3, with an
explicit swap rule: **if §4 shows rebuilds firing during dataprep, promote Lot 3
ahead of Lot 2.**

Shared invariants every lot must preserve (restated per lot only where the lot
touches them): per-item `_bulk` results in body order with today's statuses
(`created` 201 / `updated` 200 / `deleted` / `not_found` / 409 version conflict);
`_version` increments by 1 per successful write to an `_id` (including delete →
recreate within the 60 s retention window,
[state_write_history.rs:248](/home/antoinefa/src/surch/crates/surch-api/src/state_write_history.rs:248));
`_seq_no` strictly monotonic per index in commit order; `op_type=create` on an
existing `_id` fails 409 and writes nothing; `if_seq_no`/`if_primary_term` compare
against the live revision at commit time; `refresh=false` keeps today's
visible-on-next-search behavior, `refresh=true|wait_for` (folded to `true` today)
makes the batch searchable before responding; after any refresh, no `_id` is visible
twice and no superseded version matches term queries; an open scroll keeps draining
its pinned generation (`scroll_snapshot`/`scroll_view`, `resume_after_scroll`)
untouched by concurrent writes.

### Lot 1 — Fresh-path quick wins under the existing lock (one build-lane session)

**Scope** (a few hundred lines, no lock redesign, no format change):

- `crates/surch-analysis/src/char_filter.rs`: `PatternReplaceCharFilter::filter`
  ([char_filter.rs:371](/home/antoinefa/src/surch/crates/surch-analysis/src/char_filter.rs:371)) — precompute
  `replacement_has_group_ref` at construction (from the *translated* replacement);
  fast path iterates `regex.find_iter` and appends the literal replacement, slow path
  keeps `captures_iter` + `expand` ([char_filter.rs:399](/home/antoinefa/src/surch/crates/surch-analysis/src/char_filter.rs:399)).
  `OffsetCorrection` updates shared by both paths, byte-identical.
- `crates/surch-api/src/state.rs`: `upsert_document_deferred(&Value)`
  ([state.rs:3548](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3548)); in
  `apply_document_write_batch` ([state.rs:7656](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:7656)),
  for fresh inserts collect `(doc_id, indexed_fields, kinds)` from the in-hand source
  (after that doc's `ensure_fields`); new `append_prepared_to_index` (or an
  `append_to_index` overload) consumes them and skips `blob_for_doc_id` +
  `parse_source_blob`. Keep the old re-parse path for single-doc
  `upsert_document` ([state.rs:3463](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3463)) in this lot
  to bound the diff. `_update` merges keep reading the stored blob (unchanged).
- `crates/surch-api/src/bulk.rs`: owned operations end-to-end (handlers →
  `bulk_response` → `apply_bulk_operations` → `prepare_bulk_items` →
  `dispatch_bulk_request`) so sources move instead of `clone()`; cache
  `resolve_write_target` per distinct index per body; run `bulk_response` inside
  `tokio::task::spawn_blocking` from both state handlers.

**Invariants.** Bit-identical indexed fields/kinds per doc (extraction uses the same
`indexed_fields_for_document` on the same `Value`; only the serialize→`pread`→parse
detour disappears — note `to_vec`+`from_slice` round-trip is value-preserving for
validated JSON objects, so stored `_source` bytes and indexed strings are unchanged).
Dynamic mapping: per-doc `ensure_fields` still runs in body order under the lock
before that doc's extraction; `analyze_document` still sees the post-batch mapping.
All per-item results, `_seq_no`/`_version`, `op_type=create`, conditional writes,
`refresh` handling, and scroll behavior untouched (same commit path, same lock).

**Tests.** Existing `char_filter` offset/group tests must pass unchanged, plus:
fast/slow path parity property (random inputs × patterns with/without group refs,
assert identical `(text, correction.correct(k) ∀k)`); bulk parity test indexing a
mixed batch (fresh + update + delete + `_update` + dynamic new field mid-batch) and
asserting term hits, `_count`, and `_source` equality against pre-lot behavior;
concurrent smoke (8 client tasks × 50 bulks, exact count).

**Measurable gate.** On the §4 harness (deces-shaped docs, production mapping incl.
the `pattern_replace` filter): PikeVM gone from `perf` top-20; single-writer docs/s
≥ 1.5× the pre-lot baseline on the same machine; 30-writer aggregate ≥ single-writer
aggregate (serialization floor) with p99 bulk latency < 10 s at 30 writers;
`/_cat/health` (or `/`) p99 < 100 ms during saturation (proves Tokio workers freed).

### Lot 2 — Parallel prepare outside the lock; short serial commit

**Scope:**

- `crates/surch-index/src/document_index.rs`: split
  `add_documents_with_mapping_internal` ([document_index.rs:2814](/home/antoinefa/src/surch/crates/surch-index/src/document_index.rs:2814))
  into a pure `analyze` half (already `analyze_document`,
  [document_index.rs:5510](/home/antoinefa/src/surch/crates/surch-index/src/document_index.rs:5510), callable
  without `&mut DocumentIndex`) and a `merge_preanalyzed(doc_id, AnalyzedDocument)`
  entry that stamps the commit-time `doc_id` and runs today's `merge_analyzed`.
  Duplicate-`doc_id` checking moves to commit (it needs live `live_docs`).
- `crates/surch-api/src/state.rs` + `bulk.rs`: per bulk, (i) snapshot
  `Arc<IndexMapping>` per target index under a short `store.read()` (mapping is
  already `Arc` at [state.rs:3132](/home/antoinefa/src/surch/crates/surch-api/src/state.rs:3132); add the
  accessor); (ii) on the blocking/rayon pool, in parallel over items: field
  extraction + kind classify + `analyze_document` for `index`/`create` items whose
  fields are all known to the snapshot; keep the `Value` for commit-time source
  storage (no raw-byte slicing in this lot — NDJSON raw slices are a later
  micro-optimization; `to_vec` at commit stays); (iii) commit under today's
  `store.write()`: in body order — `ensure_fields` (no-op walk for prepared docs),
  conditional/`create` checks against live state, `resolve_uid`, seq/version via
  `WriteHistory`, `store_source_bytes`, `merge_preanalyzed`, budget checks once per
  batch. Fallback rule (whole batch, simple and correct): if any item is `_update`,
  has a field unknown to the snapshot, targets a missing index, or the live mapping
  `Arc` is no longer pointer-equal *and* the item's fields' analyzers differ — use
  the Lot-1 in-lock path for that batch. Start with the first three conditions plus
  pointer-inequality (conservative); relax only with tests. Deletes prepare to
  nothing (commit-only, as today).

**Invariants.** Commit order = body order = seq assignment order; a prepared analysis
is used only when the mapping it was analyzed under still governs every field of that
doc (fallback otherwise) — in particular a field introduced by an earlier doc *in the
same batch* forces fallback, preserving today's sequential `ensure_fields` semantics.
No doc becomes visible before its batch commits (prepare touches no shared state);
no half-applied item (commit is the existing single-lock section). Scroll pinning
unchanged (commit still goes through `append`/`resume_after_scroll` logic).
`refresh=true` still materializes after commit before responding.

**Tests.** All Lot-1 tests; mapping-evolution matrix (field introduced by doc 1, doc
250, concurrent second bulk; explicit `PUT _mapping` between prepare and commit via
test hook); `_update`/`detect_noop`/upsert batches forced through fallback with
identical results; concurrency stress: 30 writers × 200 bulks + 4 searchers, 0 lost
docs (exact `_count` + per-`_id` GET sweep on a sample), 0 timeouts at 10 s.

**Measurable gate.** Process CPU at 30 writers ≥ 60 % of cores (vs ~15 % today: 4.6/32);
docs/s scaling 1 → 8 → 30 writers reported; 30-writer aggregate ≥ 3× Lot-1
30-writer aggregate on the same box; lock-hold time per batch (new histogram, §4)
p50 down ≥ 5× vs Lot 1. If the gate shows commit (merge) now saturating one core,
that measurement — not speculation — scopes Lot 4.

### Lot 3 — Tombstone overwrites and deletes; `rebuild_index` off the write path

**Scope:**

- `crates/surch-index/src/document_index.rs`: `LiveDocsBitset::remove`
  (clear bit, `count -= 1`); `DocumentIndex::tombstone_docs(&[u32])` with three
  cases — doc in active segment: clear via `segment_mut`; doc in a sealed segment:
  record in a new writer-owned `pending_tombstones` bitset on `DocumentIndex`
  (global `doc_id` bits, ~3.6 MiB at 29 M docs), *not* `make_mut` per overwrite;
  doc only in `postings_builder` (active, unmaterialized): active-segment bit clear
  suffices provided readers filter (below). Fold `pending_tombstones` into segment
  bitsets (a) on merge via `merge_live_docs`, (b) at persist time by rewriting only
  affected segments (new `Arc` identity naturally misses `SegmentPersistCache`),
  so on-disk `seg-<id>.seg` needs **no format change** and old binaries read new data
  dirs (cleared bits are already representable). `scroll_reader()` clones the
  pending set as of pin time (bounded MiB copy per scroll open; paged COW only if
  measured necessary — Carbon's `Vec<Arc<[u64;1024]>>` is premature).
  Reader audit (§1.8 list is the checklist): every postings-derived count/hit path
  either intersects with liveness (`live_docs` bit ∧ ¬pending) or is explicitly
  classified approximate-until-merge with a test pinning the chosen semantics;
  `doc_value_frequencies` keeps its `index_covers_live_documents` gate (it will
  correctly fall back while tombstones are pending — verify the fallback exists at
  every caller).
- `crates/surch-api/src/state.rs`: batch and single-doc overwrite/delete become
  tombstone-old + mint-new (fresh inserts unchanged): API overlays mirror
  `delete_document_deferred` + fresh-insert halves of `upsert_document_deferred`
  (`live_count` net-zero on overwrite); `needs_full_rebuild` and the
  `rebuild_index()` calls in `apply_document_write_batch`, `upsert_document`,
  `delete_document` are deleted; `rebuild_index` remains only for `set_mapping`.
  Intra-batch duplicates: filter tombstoned ids out of the batch's prepared/append
  set so a superseded first occurrence is never tokenized/merged (its per-item
  result and seq are still emitted in order).
- `crates/surch-api/src/state_write_history.rs`: `record_overwrite(id, old, new)` —
  `version = revision(old)+1`, fresh `seq_no` via `advance`, revised-arena entry on
  `new`, `release_insert(old)`, delete-retention entry cleared;
  `record_delete` unchanged. `if_seq_no` checks keep reading `revision(old)` at
  commit.

**Invariants.** Atomic switch under the commit lock: after commit,
`resolve_uid(id) == new`, `is_live_document(old) == false`, index liveness excludes
`old`; a refresh therefore never shows both versions, and term search matches only
the new version's tokens (old tokens may still *exist* in sealed postings but must
not produce hits/totals — pinned by tests). Created/Updated/Deleted outcome mapping
unchanged (`Updated` when an old live doc existed at commit, incl. intra-batch).
`op_type=create` still 409s against the live mapping. Scrolls pinned before the
overwrite keep seeing the old version (their segments + pending-set snapshot are
immutable). Restart: persisted bitsets + dense holes reproduce exact liveness;
`source.dat` orphans from overwrites are reclaimed only by existing compaction —
state the disk-growth bound (≤ 2× source on a full-corpus re-run into a populated
index) instead of Carbon's hand-wave, and note dataprep loads a *fresh* index.

**Tests.** Unit: create→update→update→delete→recreate version/seq ladder;
intra-batch `[index A, index B(same id), delete, index C]` ⇒
`[created v1, updated v2, deleted v3, created v4]`, `_count == 1`, only `C` terms
hit; overwrite of sealed-segment doc (force tiny flush budget); scroll isolation
(open scroll, overwrite+delete half its docs, refresh, drain scroll == original set);
persistence round-trip (overwrite/delete, restart from data dir, exact count, zero
ghost term hits); deterministic state-machine property test (small id universe,
random index/create/update/delete/refresh/retry-whole-batch ops vs a
`BTreeMap` oracle — no double visibility, exact counts, old-token ⇒ 0 hits).

**Measurable gate.** Retry of an already-indexed 500-doc bulk costs ≤ 1.2× a fresh
500-doc bulk (p50, same harness), before *and* after an intermediate `_refresh`;
`rebuild_index` call counter == 0 across the mixed-workload stress; peak RSS during
a 2 M-doc load with 10 % overwrites ≤ 1.1× the pure-insert RSS (no doubling).

### Lot 4 — Only if measured necessary: commit scaling, budgets by default, admission

Trigger: Lot 2/3 gates show serial commit (merge + source append under
`store.write()`) capping throughput below ES at equal CPU, or tail latency from
in-lock seals breaking the 10 s timeout at scale. Contents, in order: (i) code
defaults for the two budgets (`SURCH_FLUSH_BUDGET_BYTES` → 256 MiB,
`SURCH_DENSIFY_BUDGET_DOCS` → 500 k–1 M when unset; explicit `0` still disables) so
pod safety no longer depends on deployment env — with the overlay/builder math from
§1.7 in the commit message; (ii) seal/densify latency: freeze-and-handoff (seal by
`mem::take` under the lock, build FST/dense off-lock, publish by pointer swap) *or*
smaller budgets — choose by §4 spike measurements; (iii) per-index writer lock
(catalog `RwLock` only for create/delete/alias; searches keep borrowing under a
per-index read guard) — explicitly *without* Carbon's NRT visibility change and
without group-commit coalescing unless commit-queue measurements demand it;
(iv) bounded bulk admission — **implemented in lot L71 (PR #88)** in
`crates/surch-api/src/bulk_executor.rs`: modeled on `search_executor`'s admission
(fixed slots, FIFO wait, rejection past the bounds) but **no dedicated threads** — a
fair Tokio semaphore (`SURCH_BULK_THREADS`) plus `spawn_blocking` on Tokio's blocking
pool ([bulk.rs:282](/home/antoinefa/src/surch/crates/surch-api/src/bulk.rs:282)); the
queue **queues** under load, bounded in requests (`SURCH_BULK_QUEUE_CAPACITY`, default
10 000) and bytes (`SURCH_BULK_QUEUE_BYTES`, default 256 MiB); rejection only past
those bounds, as a **per-item 429 `es_rejected_execution_exception` inside an HTTP
200 response**, not an HTTP 429
([bulk.rs:320](/home/antoinefa/src/surch/crates/surch-api/src/bulk.rs:320)) — the item
form the dataprep retries (claim 13, verified lot L71).

**Gate (program-level, closes the incident).** Full dataprep shape on 32 vCPU /
10 Gi limit: 28.9 M docs, 30 writers, bulk 500, 10 s timeout ⇒ 0 dropped sub-chunks,
0 client timeouts, exact final `_count`; throughput ≥ ES 8.6.1's ~69 k docs/s at
equal CPU (report CPU-seconds per 1 M docs for both); peak RSS ≤ 7.5 GiB; duplicate
retry batch within ±20 % of fresh batch. Carbon's 110–140 k docs/s / 250 CPU-s
figures are NOT adopted as gates — they are underived; ≥ ES at equal CPU is the
contract, headroom is reported, not promised.

## 4. Measure first (Rust / existing tools only, before Lot 1)

0. **Env fact-check (5 min, no code).** Print the candidate image's actual env
   (`SURCH_FLUSH_BUDGET_BYTES`, `SURCH_DENSIFY_BUDGET_DOCS`, `SURCH_SOURCE_COMPRESS`,
   search-thread vars) and confirm whether anything polls `/_surch/stats` or
   `_search` during dataprep (access logs). This decides §1.5/§1.7 relevance.
1. **Four counters, one bench binary.** Add process atomics (mirroring the existing
   `ID_MAP_MATERIALIZATIONS` pattern) for: `rebuild_index` calls + ns,
   `ensure_terms_ready` materializations + ns (builder clone+build),
   `maybe_flush`/`maybe_densify` firings + ns, and write-lock hold ns histogram
   (sampled). Drive them from a new `cargo bench`/bin target in the `surch-api`
   crate (in-process `AppState`, deces mapping + `pattern_replace` filter, synthetic
   deces-shaped docs): 200 k docs at 1/8/30 writers × {0 %, 1 %, 10 % duplicate-`_id`
   mix}. Decision outputs: rebuilds > 0 at 0 % intentional duplicates ⇒ data has
   collisions, promote Lot 3; materializations > #refreshes ⇒ find the poller;
   neither ⇒ Amdahl floor confirmed, Lots 1–2 as ordered.
2. **Attribution for `memcmp` (9.2 %).** Re-run `perf record -g` (call graphs) on the
   bench at 30 writers; confirm/refute "serial `PostingsBuilder::add` BTree lookups"
   vs per-doc `BTreeMap` in analysis. If merge dominates even after Lot 2, Lot 4
   gains a scoped item (per-batch term pre-aggregation sorted outside the lock,
   merged by linear scan) — Carbon §4.1(3)'s decision gate, kept.
3. **Char-filter micro-bench.** Criterion-style bench in `surch-analysis`:
   `captures_iter` vs `find_iter` vs `replace_all` on deces name strings with
   `[^\p{L}[0-9]]` → `" "`, asserting identical output + `OffsetCorrection`. This is
   Lot 1's before/after proof in miniature.
4. **Baseline table to fill per lot** (same harness, same machine): docs/s at
   1/8/30 writers, bulk p50/p95/p99, CPU % (process), peak RSS, retry-batch p50
   ratio, terms-build count. No lot merges without its row filled.

## 5. What must NOT be done

- **No on-disk format change without a migration story.** Lots 1–3 above need none:
  tombstones ride the already-persisted segment live-bitset and dense holes. Any
  future change (e.g. a separate tombstone file, META fields) must specify format
  version handling, old-binary/new-data and new-binary/old-data behavior, and a
  restart test — Carbon's `tombstones.bin` (new file, atomic rename, CRC) is
  rejected as unnecessary surface.
- **No doubling of index memory (10 Gi pod, ~5 GiB base RSS on deces).** No
  full-index shadow copies, no `ArcSwap` whole-index snapshots that retain two
  generations of postings, no unbounded `PostingsBuilder`/overlay growth (budgets
  bounded per §1.7/Lot 4), background merges capped and streaming (existing
  tiered-merge machinery), coalescing/in-flight buffers byte-bounded if ever added.
- **No visibility-semantics change in disguise.** Do not adopt Carbon's NRT
  published-snapshot model as a side effect of a perf lot; `refresh` behavior
  changes need their own decision + oracle tests.
- **No 429-based flow control until the dataprep's 429 handling is verified** in its
  source; a rejection the client drops is data loss, which fails the primary goal.
- **No heavy new dependency** (no roaring/arc-swap crates needed: the in-repo
  bitset, `search_executor` patterns, and `std` synchronization suffice).

Carbon design: ACCEPT WITH AMENDMENTS

Ordered lot list:

1. Lot 1 — Fresh-path quick wins: `find_iter` char-filter fast path, kill the JSON
   re-parse and dispatch clones, hoist target resolution, `spawn_blocking` for bulk.
2. Lot 2 — Parallel prepare (extract + classify + analyze) outside the write lock;
   short serial commit; conservative whole-batch fallback on mapping evolution.
3. Lot 3 — Tombstone overwrites/deletes on the existing segment live-bitset (+
   pending set for sealed segments, folded at merge/persist; no format change);
   `rebuild_index` off the write path; `WriteHistory::record_overwrite`.
   (Promote ahead of Lot 2 iff §4 counters show rebuilds firing during dataprep.)
4. Lot 4 (gated on Lot 2/3 measurements) — Budget code-defaults, seal-latency fix,
   per-index writer lock without NRT change, queueing bulk admission (429 only past
   a hard bound, after client verification); closes with the full 28.9 M dataprep
   gate (0 loss, exact `_count`, ≥ ES docs/s at equal CPU, RSS ≤ 7.5 GiB).



