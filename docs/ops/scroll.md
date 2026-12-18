# Scroll readers and writes

Each open scroll keeps a point-in-time view. The first reader after
ingestion seals pending writes in memory. Only an explicit refresh or
the usual commit paths make them durable. Readers of the same generation
share the index, source file, prefix postings and ID maps.

Fresh inserts can continue during a scroll. They start a new active
segment and a new prefix layer. Refresh appends a chunk of IDs and
merges the forward FST. Optional compaction waits for readers to leave.

Replacing or deleting a live document still requires a full source
replay in Surch. While a scroll pins the affected segments, Surch
refuses this replay if the index exceeds 65,536 document slots, 64 MiB
of written source or 64 MiB of accounted index memory. A document write
or bulk item fails with HTTP status 429 and
`es_rejected_execution_exception` before changing the revision.
Mapping changes that require the same replay are also refused.
Clear the affected scrolls or let them expire, then retry the failed
items. The infallible in-process write helpers signal refusal by
panicking after releasing the store lock. Use the batch API for
per-item errors.

## Admission

Set `search.max_open_scroll_bytes` to an integer byte count in the
`persistent` or `transient` group of `PUT /_cluster/settings`. The default
is 8 GiB per process. The independent `search.max_open_scroll_context`
limit defaults to 500. Null resets either setting. A lower limit affects
new contexts. Existing pages keep their reservation until released.

The byte budget counts estimated pinned heap, including the first
reader of each sealed generation, even when the live index still uses
it. A generation is charged once across readers. Distinct generations
are charged independently, including any common segments. The charge
uses the index memory gauges with additional prefix overhead, dense
maps, source block directory and mapping/settings. Each context also
reserves 4 KiB plus 16 times the request length and 4 KiB per index
plus twice the name length. This estimate excludes file-backed payloads,
OS page cache, allocator overhead and temporary search workspace.
Over-budget opens fail with 429 and `circuit_breaking_exception`.

`GET /_cluster/settings` reports the configured scroll limits in both
groups. Transient overrides persistent. Both groups are process-local
and reset on restart. Other keys in the two groups are accepted as
no-ops and omitted from the response.
