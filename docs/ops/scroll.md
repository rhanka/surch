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
