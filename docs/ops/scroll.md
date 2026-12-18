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

Fresh inserts can continue during a scroll. They start a new active
segment and a new prefix layer. Refresh appends a chunk of IDs and
merges the forward FST. Refresh folds released ID and prefix layers
into a writable tail and applies tiered merging to private segments.
There are at most 16 frozen ID chunks and 16 frozen prefix layers.
Beyond 16 additional sealed segments the writer merges adjacent
deltas, preferring private inputs. The configured per-merge document
limit still applies. Older readers retain their own inputs. After the
last reader leaves, the next write and refresh can reclaim the base.

Replacing or deleting a document and changing the mapping replay live
sources on the writer. Existing scrolls keep their original segments,
mapping and source slots. A pinned reader never rejects these writes.
Allow memory for the live rebuild alongside the previous generation.
Analysis during that replay runs in batches of 4,096 documents.

## Admission

Set `search.max_open_scroll_bytes` to an integer byte count in the
`persistent` or `transient` group of `PUT /_cluster/settings`. The default
is the larger of 8 GiB and one quarter of the smaller of `SURCH_MEMORY_LIMIT_BYTES` (a positive
integer) and the finite Linux cgroup v2 `memory.max` limits visible to
the process. Surch reads these once on first use. With neither limit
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
