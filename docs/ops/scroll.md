# Scroll readers and writes

A scroll sees the same writes as a search at open time. All requested
indices are captured under one lock. A clean, refreshed index needs
only a read lock. For dirty indices Surch prepares dictionaries under
a shared lock, rechecks the writer generation and seals source blocks
and ID maps under exclusive access. A reader shares postings and ID
maps, leaving the builder with the writer. Only readers keep older
views alive.

The document and bulk routes accept Elasticsearch 7 refresh policies.
Both `true` and `wait_for` make the affected indices searchable before
the response. Surch implements both synchronously because there is no
periodic refresh task. Omitted or `false` lets search materialize terms
on demand. These visibility barriers do not commit to disk. Explicit
`_refresh` remains the persistence boundary.

A fresh insert after refresh starts an active segment beside the
sealed postings. Only an actual reader requires the writer to detach
its directory. When a reader shares the ID maps, the writer freezes
the old tail, appends a new chunk and merges the forward FST. On
release, refresh folds at most 64 KiB of private ID buffers into the
tail. Large bases remain directly addressable without relocation.

The directory holds at most 16 frozen ID chunks and 16 frozen prefix
layers. A full directory consolidates newer layers independently of
reader release. The segment limit is the initial base plus 16 sealed
deltas and one active segment. Ordinary merges respect
`SURCH_MERGE_MAX_DOCS`. At overflow Surch prefers an eligible private
pair, then an eligible shared pair. When none fit, the smallest
adjacent delta pair is merged even if it exceeds the tier limit.
Allow for that transient allocation. The original base is excluded.
Readers keep their original inputs.

Replacing or deleting a document and changing the mapping replay live
sources on the writer. Existing scrolls keep their original segments,
mapping and source slots. A pinned reader never rejects these writes.
Allow memory for the live rebuild alongside the previous generation.
Analysis during that replay runs in batches of 4,096 documents.

## Admission

Set `search.max_open_scroll_bytes` to an integer byte count in the
`persistent` or `transient` group of `PUT /_cluster/settings`. The default
is the larger of 8 GiB and one quarter of the smaller of
`SURCH_MEMORY_LIMIT_BYTES` (a positive integer) and the finite Linux
cgroup v2 `memory.max` limits visible to the process. Surch reads these once on first use. With neither limit
available it keeps the 8 GiB fallback. The environment variable sizes
scroll admission only. Enforce the actual process limit separately.

The independent `search.max_open_scroll_context`
limit defaults to 500. Null resets either setting. A lower limit affects
new contexts. Existing pages keep their reservation until released.

The byte budget counts the context and estimated heap held exclusively
by readers. On an unchanged index, only the context is charged. Shared
segments, prefix layers, ID chunks, forward maps, source directories,
mappings and settings are identified by allocation and counted once
when the writer drops them. The last reader releases the charge.
A write can take usage over the limit. It still succeeds, and subsequent
opens must fit within the budget. Each context
reserves 4 KiB plus 16 times the request length and 4 KiB per index
plus twice the name length. This estimate excludes file-backed payloads,
OS page cache, allocator overhead and temporary search workspace.
Over-budget opens fail with 429 and `circuit_breaking_exception`.

`GET /_cluster/settings` reports the configured scroll limits in both
groups. Transient overrides persistent. Both groups are process-local
and reset on restart. Other keys in the two groups are accepted as
no-ops and omitted from the response.

## Sizing deces

Use the 28,917,511-document index with the same disk settings as
production. Measure the Prometheus gauge `surch_scroll_pinned_bytes`
before and after opening a representative scroll on the refreshed
index. The increase should equal context overhead. Compare that with
usage after an append, after an update that replaces the postings,
and after clearing the last reader. Measure peak RSS separately during
a simultaneous rebuild and search. The 8 GiB compatibility floor can
equal or exceed the whole pod limit. It does not reserve physical RAM
or prevent OOM. Set an explicit lower budget based on measured overlap.

## Local measurements

The ignored tests in `crates/surch-api/tests/scroll_memory.rs` run
with `--include-ignored --nocapture --test-threads=1`. Both runs used
the unoptimized Linux test profile in an 8 GiB scope. Run 1 was the
initial check and run 2 used the final build. These are small in-process
checks. Production deces RSS and latency still need
a representative replay.

The previous bulk comparison included different refresh paths.
Without a scroll, the first append rebuilt all 4,096 existing
documents. With a scroll it forked the sealed postings. That
asymmetry explained the earlier apparent speedup. Both paths now
fork. Seven timed samples appended 4,096 documents in batches of 512
after one warm-up. They excluded scroll admission and final refresh.

| Run | Open scrolls | Median | Documents/s |
| ---: | ---: | ---: | ---: |
| 1 | 0 | 57.25 ms | 71,548 |
| 1 | 1 | 65.87 ms | 62,181 |
| 2 | 0 | 47.83 ms | 85,637 |
| 2 | 1 | 47.61 ms | 86,031 |

The variation across runs exceeds the final difference between arms.
These samples do not establish a throughput improvement.

The search check alternated 100 requests per layout after 10 warm-ups
with response caching disabled. Each term query returned the same
512 matches and top ten hits on 8,192 documents. The fork kept one
reader open and disabled tier merging to exercise the ceiling.

| Run | Segments | p50 | p95 | p99 | Max |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 1 | 2.144 ms | 3.265 ms | 3.641 ms | 4.130 ms |
| 1 | 18 | 2.235 ms | 3.434 ms | 3.877 ms | 4.279 ms |
| 2 | 1 | 1.819 ms | 2.682 ms | 3.115 ms | 3.144 ms |
| 2 | 18 | 1.965 ms | 2.639 ms | 3.011 ms | 3.065 ms |

The final 500-reader check sampled process RSS at 64,688 KiB before
opening, 65,000 KiB after one reader, 70,388 KiB after 500, 70,416 KiB
after bulk plus refresh and 71,160 KiB after clear (the high-water
mark).
Process RSS includes allocator retention and earlier test activity.
