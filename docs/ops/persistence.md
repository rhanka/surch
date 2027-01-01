# Persistent data directory (`SURCH_DATA_DIR`)

Plan: `plan/mvp-matchid.md` lot L6, step 1. Design:
`docs/paper/persistence-iceberg-architecture.md` (segments + atomic
manifest). This page is the operator view of what is implemented.

## Why

Without a data directory Surch keeps no state across a restart: the
postings, `_source` and sub-field spill files are `TMPDIR` tempfiles
deleted when the process exits, and mappings, settings and aliases live
only in memory. For matchID (29.3 M documents, production node 4.5 GiB /
1 core) a pod restart means hours of re-indexing. With `SURCH_DATA_DIR`
set, every index is committed to disk at each `_refresh` and reopened at
startup without re-analysing a single document.

## Enabling

| Variable | Effect |
|---|---|
| `SURCH_DATA_DIR=/path` | Persist under `/path`, reopen everything at start. Unset (default): historical in-memory engine, byte-for-byte unchanged. |
| `SURCH_DATA_VERIFY=size` | At start, check data files by existence + length only (skip the blake3 re-hash of `.pst`, `.sub`, `source.dat`). Default: full blake3 verification. Framed metadata files are always hash-checked. |
| `SURCH_INTEGER_MIGRATION_LIMIT=N` | Maximum live document count allowed for automatic v2 integer migration at server open or restore. Default: `1000000` (fail-closed above 1 M documents so production boots never trigger a long silent rebuild). Any empty, negative or unparseable value fails closed with an error. |
| `SURCH_MIGRATION_FLUSH_BUDGET_BYTES=B` | Per-chunk `SlotBuilder::memory_bytes` threshold during streaming v1/v2 -> v3 migration. Default: `67108864` (64 MiB), capped by `SURCH_FLUSH_BUDGET_BYTES` when lower. |

At start the server takes an exclusive lock (`LOCK`, `flock`) on the
directory: a second process on the same directory refuses to start. It
then points every spill tempfile (postings segments, sub-field columns,
merge scratch, the live `_source` store) at `<data>/tmp`, the same
filesystem as the index directories, so sealing a segment is a hard
link, never a copy.

Linux only (the target image is distroless glibc). The mount must
support hard links and `rename(2)`; a local volume (PVC, hostPath, NVMe)
is the expected backend. Network filesystems without POSIX rename
semantics are not supported.

## Offline migration (`surch-api migrate`)

Indices above `1 000 000` live documents with unverified v2 integer terms are
refused fail-closed at server startup so a production pod never stalls on a
long rebuild behind a health probe. To convert a legacy data directory offline
without starting the HTTP server or background refresh timers, run:

```bash
SURCH_POSTINGS_DISK=1 SURCH_IDMAP_DISK=1 SURCH_PREFIX_DISK=1 \
  SURCH_MIGRATION_FLUSH_BUDGET_BYTES=67108864 \
  surch-api migrate --data-dir /data
```

`--data-dir <path>` takes precedence over `SURCH_DATA_DIR` (used as fallback
when `--data-dir` is omitted). The command takes the exclusive `LOCK` on the
data directory, migrates every eligible v1/v2 index one at a time with no
document-count cap (`u32::MAX`) while still enforcing `SURCH_POSTINGS_DISK=1`
above `1 000 000` live documents, logs a per-index summary (`migrated`,
`reindexed`, segment counts, manifest generations, duration), and exits `0`.
Re-running `surch-api migrate` on an already migrated v3 directory is
idempotent (`migrated=false`, `reindexed=0`, manifest generation unchanged).

## Planned shutdown

On SIGTERM or SIGINT, waiting and newly submitted search requests receive
HTTP 429 with `server is shutting down`. Searches already assigned a worker
and every child of an open `_msearch` can finish. The server stops accepting
connections, drains in-flight requests and refreshes each persistent index,
including large indexes excluded from idle commits. A commit error is logged
and causes a nonzero exit after the remaining indexes have been attempted. Allow
enough time for the drain and **all** commits. Helm defaults to
`terminationGracePeriodSeconds: 120`. Increase this for slow volumes
and large workloads. The server handles the signal directly. A preStop
refresh could miss writes accepted while that refresh was running.

After the commits the server closes its state: background work that is queued
is dropped, merges and folds in progress are cancelled, and the seal or the
`fsync` in progress ends, before the lock of the data directory is released.
This also holds for a program that embeds `AppState`: once its last handle is
dropped the directory can be opened again. Dropping commits nothing.

SIGKILL, a grace period timeout or a crash can still lose acknowledged
writes since the last commit. Use an explicit successful `_refresh`
where durability is required before shutdown.

What happens when the process has no file descriptor left:
[file-descriptors.md](file-descriptors.md).

## On-disk layout

```
<SURCH_DATA_DIR>/
├── LOCK                         exclusive process lock
├── ALIASES                      framed "ALIA": every alias -> {index: definition}
├── tmp/                         spill tempfiles of the running process (wiped at start)
└── indices/
    └── i-<escaped index name>/  one directory per index ([a-z0-9._-] kept, other bytes %XX)
        ├── MANIFEST             framed "MANI": the committed generation (atomically replaced)
        ├── source.dat           append-only _source store (raw / zstd per doc / D1 zstd blocks)
        ├── meta-<id>.meta       framed "META": mapping, settings, counters, D1 block directory,
        │                        index_prefixes side postings, document write metadata
        ├── ids-<id>.ids         framed "IDMP": uid -> doc_id FST, doc_id -> uid, packed _source slots
        ├── seg-<id>.seg         framed "SEGM": one sealed segment's resident state
        ├── seg-<id>.pst         that segment's FoR postings file (existing encoding, linked as-is)
        └── seg-<id>.sub         that segment's spilled sub-field columns (existing encoding)
```

`<id>` is a per-index counter that is never reused; a file is written
once and never modified. `source.dat` is the only file that grows: it is
append-only and the manifest records its valid prefix length.

### Framed files

Every file holding state that used to be resident-only starts with a
52-byte header:

```
magic "SRCH" (4) | kind (4, e.g. "MANI") | format version u32 LE |
payload length u64 LE | blake3-256 of the payload (32)
```

The reader checks magic, kind, version and exact length before decoding,
hashes the payload while decoding, and refuses a trailing byte. Format
versions: `MANI`/`IDMP`/`ALIA` = 1, `META` = 5 (`surch-api::persist`;
formats 2 through 6 open. Format 2 has no aggregation value kinds.
Formats 2 and 3 have no field `ignore_above`. The next commit writes format 6
if any field or subfield declares `index_options`, and format 5 otherwise),
`SEGM` = 3 (`surch-index::document_index::SEGMENT_FORMAT_VERSION`; format 3
persists a per-segment `unpurged_dead` counter right after `live_docs` —
validated against the segment's holes on open — and marks segments with
coerced integer postings. Formats 1 and 2 still open: the reader first peeks
only the 52-byte `.seg` headers without decoding segment payloads. Format 1
dictionaries may lack the synthesized `""` keyword term, so the first reopen
always migrates from `_source` before serving. Format 2 has no persisted
`unpurged_dead` counter, so reopen derives it from the segment's holes; when
metadata or narrow (`byte`/`short`) term checks detect unverified integer
terms — an integer field whose `META` value kind is not `Integer`/`NoValue`,
a `byte`/`short` field with non-canonical or out-of-range v2 terms, or an
integer sub-field — reopen migrates from `_source` into format 3 when
`live_count` is at most `SURCH_INTEGER_MIGRATION_LIMIT` (default `1 000 000`),
and refuses to open above that limit. Otherwise format-2 segments open
directly and their `.seg` files are rewritten as format 3 on the first commit
while keeping their `.pst` and `.sub` files. Migration strictly reindexes
every live `_source` document by streaming contiguous `doc_id` chunks bounded
by `SURCH_MIGRATION_FLUSH_BUDGET_BYTES` (default 64 MiB), verifies the
reindexed count against `live_count`, reuses `source.dat` and `ids-*.ids`
without rewriting them, purges deleted documents (`docs.deleted = 0`),
re-anchors on-disk prefix postings when `SURCH_PREFIX_DISK=1`, and commits
the format-3 generation atomically in place — refusing the open before the
manifest rename if any document cannot be reindexed, if the commit fails, if
`live_count > SURCH_INTEGER_MIGRATION_LIMIT` (for unverified v2 integer
terms), or if `live_count > 1_000_000` without `SURCH_POSTINGS_DISK=1`: no
partially rebuilt index is served, and a restart never redoes a committed
migration).

### What each file holds

- `SEGM`: doc range (`doc_base`, `doc_count`), live-docs bitset, per-segment
  unpurged dead-document counter (format 3), per-field BM25 length stats
  (Lucene SmallFloat norms, 1 byte/doc), sub-field columns (resident dict +
  codes, or the spill descriptors into `.sub`), and the resident part of the
  term dictionary: per-field FST bytes, CSR / descriptor channels
  (RAM-postings mode or disk-mode fallbacks), roaring side tables of
  high-`df` terms (container-level encoding), the P2 page digests and codec
  counters.
- `.pst`: unchanged C1/D2 layout — FoR blocked payloads, packed block
  directories (10 B/entry) and `TermEntry` tables (28 B/term). With
  `SURCH_POSTINGS_DISK=1` the reopened index reads postings from it
  through the same `pread` + P2-verified path as before the restart.
- `.sub`: unchanged S5c layout (dict offsets, dict bytes, codes).
- `source.dat`: unchanged `mmap M1` / tranche 2b / D1 encodings; the D1
  block directory (8 B/block) lives in `META`.
- `IDMP`: the dense id maps of lot C2 (`forward` FST, `reverse_uids`,
  `reverse_offsets`, packed `documents` slots).

## When state is committed

| Event | Committed |
|---|---|
| `PUT /<index>` (create) | empty index + its aliases |
| `POST /<index>/_refresh` | full new generation of that index + aliases |
| `PUT /<index>/_mapping`, mapping merge | the index is sealed (as a refresh) and committed |
| `POST /_aliases`, alias add/remove | `ALIASES`, one atomic rename for the whole batch |
| `DELETE /<index>`, `remove_index` alias action | the index directory is removed |

Documents written after the last `_refresh` are **not** durable: a crash
loses them (there is no translog; design §9 "Append-only WAL: skipped").
The bulk-then-refresh loading pattern (matchID) is fully covered.
`_bulk?refresh=true` and single-document `PUT /<index>/_doc/<id>` do not
go through `_refresh` today: send an explicit `POST /<index>/_refresh`
after them to make the result durable. `_snapshot/.../_restore` commits
the restored index before answering (L6.2, `docs/ops/snapshot-v2.md`),
and `PUT /<index>/_settings` commits the new settings.

**Idle auto-commit (small indices).** With a data directory, the server
also commits, as a `_refresh` would, every index that has uncommitted
writes, holds at most `SURCH_AUTO_COMMIT_MAX_DOCS` live documents
(default 100 000) and received no write during one whole
`SURCH_AUTO_COMMIT_INTERVAL_MS` interval (default 1000 ms; `0` disables
it). This makes isolated acknowledged writes such as matchID's restore
marker durable without a client-side `_refresh`. Large indices are
excluded on purpose: a write that follows a refresh rebuilds the whole
index (`append_to_index`), so auto-committing a large index during a bulk
load that pauses would turn into repeated full rebuilds; large indices
keep the explicit bulk-then-`_refresh` contract.

Format 5 commits the document write history in the same generation as the
documents: per-document versions, each index's next write sequence number,
and the unexpired delete versions. Surch has one primary per index, so
`_primary_term` is always 1. Every write that reaches the index takes the
next `_seq_no` (from 0), which is why a `_bulk` item answers the sequence a
client reads back from `GET /<index>/_doc/<id>`; a `noop` update takes none,
as in Elasticsearch. `_version` starts at 1 for a new document and grows by
one per write. Deleting a missing document is version 1, and a document
re-created within 60 seconds of its delete continues past the delete version
(Elasticsearch `index.gc_deletes` semantics, persisted across a committed
restart); past that window the version restarts at 1.

Because there is no translog, a sequence number is only promised for a write
a commit kept: a crash rolls back uncommitted documents and their write
history together, so a reused `_seq_no` only ever belongs to a write that was
lost with it. The in-memory mode starts from empty indices.

Formats 2 through 4 carried no write history. On first open every surviving
document starts at version 1 and derives its sequence from its internal
insertion ID (derived numbers stay below the next write); the next write
starts at the saved document ID high-water mark, deletion slots included.
Earlier versions and delete tombstones cannot be reconstructed from those
formats, so a document updated before the upgrade answers version 2 on its
next write even though a version 2 was already issued once.

The history costs 16 bytes per rewritten document, on disk and in memory: a
4-byte slot in a per-256-id array plus 12 bytes of arena, a 32-bit version and
a 64-bit sequence number. Dense, that is 462.4 MB for 28.9 M rewritten
documents (16 bytes times 28.9 M, decimal MB). That figure is a packing
estimate for a fully rewritten corpus, not a resident-memory guarantee. The
slot array is allocated per block of 256 document ids, so a block holding a
single rewritten document already costs its 1 024 bytes of slots: a sparse
rewrite pays up to 64 times the per-document slot figure. The slot array and
the two arenas also keep the capacity they grew to when entries are released —
a freed slot is reused before the arena grows, so the tables stop following the
churn, but memory allocated for a peak stays allocated. A version saturates at
4 294 967 295 writes to one document instead of wrapping. An insert that
followed an update or a delete costs 16 bytes per sequence gap (one entry per
step, never per write), and a step is released as soon as every document it
introduced is deleted, so the table is bounded by the live documents rather
than by the churn history. A bulk of fresh inserts adds nothing, so append-only
ingestion keeps `META` small. A delete tombstone is released by the next write
and by the next commit once its 60 second window has passed, instead of waiting
for another delete.

A commit only writes what changed: segments already on disk are
recognised by identity and never rewritten; `ids-*.ids` is rewritten
only when the id maps changed; `meta-*.meta` is small except for the D1
block directory. A segment that only lost documents gets a new `.seg`
file and keeps its `.pst` and `.sub`. The id-maps rewrite is O(corpus)
per refresh that changed them.

**What a `_refresh` answers for.** Every write acknowledged before the
request arrived is visible to searches and durable when it answers 200.
Writes and searches of the index go on while it commits. A write
acknowledged during the request may or may not be in the commit; if it is
not, the next one has it. A commit never holds a part of a document, nor a
write without those of the same index sequenced before it: it is one
published state of the index. When the request fails, the previous commit
stays, whole, and the index keeps serving.

**Refreshes that do not commit.** With an explicit
`index.refresh_interval`, the periodic refresh, and the publish that
`refresh=wait_for` waits for, make writes visible and commit nothing. A
crash takes back what they showed since the last commit. `-1` stops the
periodic refresh; it is no promise that nothing becomes visible: a full
write buffer, a commit (that of an idle small index included), and a
change of the mapping or of the settings publish too. Without the setting,
a search sees every write acknowledged before it, as before.

## Crash safety

A `_refresh` writes its generation without holding the index. It first
pins one published state: the segments, the id maps and the write history
of the same publish, none of which ever changes again. The other commits
(create, mapping, settings, restore, snapshot) own the index while they
write the same files in the same order. Commits, deletes and replacements
of one index take turns, so two generations are never written at once.

Files are written in parallel within steps 1-3; each step below that
starts after them waits for all of them.

1. `source.dat`: in-progress D1 block sealed, then the space reserved past
   the last write given back (best effort: skipped while other writes still
   have a place reserved in the file). The step that hashes the new range
   then `fsync`s the file; reachable as `<index>/source.dat` (hard link on
   first commit, same inode afterwards).
   Bytes past the committed length belong to later writes; blocks that
   already had their place in the file when the length was taken are
   waited for, since the hash covers them.
2. New segment files: `.pst` / `.sub` trimmed and linked, `fsync`ed;
   `.seg` written and `fsync`ed.
3. `ids-*.ids` (if changed) and `meta-*.meta`, `fsync`ed.
4. `fsync` of the index directory.
5. `MANIFEST.tmp.<pid>.<nonce>` written + `fsync`, `rename` over
   `MANIFEST`, `fsync` of the directory — **the commit point**.
6. Files no longer referenced are deleted (best effort).

| Crash | On disk | After the next open |
|---|---|---|
| during steps 1-4 | the previous manifest, new files nobody names | the previous commit; the new files are swept, `source.dat` is cut back |
| during step 5, before the rename is durable | either manifest, whole | the commit it names |
| after step 5 | the new manifest, perhaps files of the previous one | the new commit; those files are swept |

Large segments and full 64 MiB pieces of `source.dat` are `fsync`ed and
hashed by a background thread before any commit needs them. Nothing names
them until a manifest does, and step 1-2 `fsync`s the same files again: the
thread only makes that short. A commit that fails never lets another one
use its file names.

**When one of these background `fsync`s fails, or the `fsync` by a commit of
`_source` or of the data files of a segment, the index refuses every
commit until the process restarts**: `_refresh`, settings and mapping
changes and snapshots fail with `the disk refused data written since the
last commit`, followed by the file and the error. The system reports a
failed write-back only once, so the `fsync` of a later commit could succeed
on data that is lost. The other files of a commit are written again as a
whole by the next one, so their failed `fsync` fails that commit only, and a
file that cannot be opened is not a failed `fsync`. Before step 4 a commit waits for the background
`fsync` in progress, and none starts until step 5 is over, so a failure
never falls between the check and the commit point. The index goes on
serving, unpersisted writes included; a restart reopens the last commit, and
what was written since must be sent again. Fix the disk first.

Argument: before step 5 completes, `MANIFEST` is the previous generation
and still names only files that existed and were durable when it was
committed — nothing in steps 1-4 modifies or deletes an existing file
(new names only; `source.dat` only grows past the committed prefix).
After step 5, every file the new manifest names was `fsync`ed in steps
1-4. `rename(2)` makes the switch atomic, so a reader of the directory
sees one generation or the other, never a mix. Index deletion is a single
rename out of the `i-*` namespace, then the recursive removal.

At start (`AppState::open_with_data_dir`):

1. `tmp/` is emptied, half-deleted `.deleted-*` directories and
   `ALIASES.tmp.*` are removed.
2. An index directory without `MANIFEST` was never committed (crash
   before its first rename): removed.
3. For each `MANIFEST`: files it does not reference (generation orphans,
   `MANIFEST.tmp.*`) are deleted; `.pst` / `.sub` are checked (length,
   blake3) and `source.dat` per committed chunk (blake3 of each grown
   range); `source.dat` is truncated back to the committed length.
4. `META`, `IDMP`, `SEGM` are decoded with their checksums; id maps and
   block directories are bounds-checked against `source.dat`.
5. `ALIASES` is loaded; entries pointing at missing indices are dropped.

**Fail closed**: any missing file, short file, checksum mismatch,
structural inconsistency or format-version mismatch aborts the start
with an error naming the file, e.g.

```
surch-api: cannot open SURCH_DATA_DIR /data: /data/indices/i-deces/seg-00000003.pst:
truncated or resized file (expected 41213 bytes, found 20606)
```

Operator action: restore the index from a segment snapshot
(`docs/ops/snapshot-v2.md`, no re-indexing) or move the directory aside
and re-index. Never edit files in place.

`tmp/` also holds the L6.2 snapshot pins (`tmp/snapshot-*`, hard links of
a committed generation being uploaded) and restore staging directories
(`tmp/restore-*/i-<index>/`, downloaded files before the atomic rename
into `indices/`); both are removed when the operation ends and swept at
start after a crash.

## Behaviour after a restart

- No document is re-analysed: the reopened term dictionaries are the
  persisted ones (`index_terms_build_count` stays 0, asserted by the
  test suite), postings / `_source` / spilled sub-fields are read
  through the same `pread` paths, so RSS after reopen stays at the
  resident structures (FSTs, id maps, norms, roaring, digests).
- Search responses are byte-identical to the ones served before the
  restart (scores, sort values, aggregations, order), `took` excepted.
- The reopened index is in the state a `_refresh` leaves behind: a
  later write takes the existing post-refresh `rebuild_index()` path
  (re-analysis of the live documents), exactly as it would without a
  restart.
- Per-index test/ops overrides (`set_postings_disk_enabled`, flush
  budget, merge fan-in) are not persisted; the reopened segments keep the
  layout they were built with and the next rebuild follows the
  environment flags.

## Downgrade safety (Lot B tombstones)

**Never open a data dir written by a Lot-B (tombstone) binary with an
older, pre-Lot-B binary.** Lot B records overwrites and deletes as
tombstones: `.seg` live-doc bits, zeroed id slots in the dense id maps,
and raw prefix side tables that still contain dead doc ids. A pre-Lot-B
binary has no zeroed-slot guard in `DenseIdMaps::uid` and no
postings/prefix filtering behind `has_tombstones`, so it serves ghosts
(dead documents) and double-visible `_id`s — and a full merge does not
make the dir safe for an old binary, because raw prefix side tables and
stale reverse spans survive merges.

The only supported downgrade path is logical: take a logical snapshot
(ES snapshot API v1, `docs/ops/snapshot-plan.md`) or re-ingest the
documents into a fresh index/data dir with the older binary. Physical
(segment-file) snapshots and restores (`docs/ops/snapshot-v2.md`) pin a
persisted generation and are only safe between binaries that share the
same tombstone semantics.

## Not covered yet (L6 step 2+)

- ~~S3 snapshot of sealed segment files~~: done in L6.2, segment
  snapshots v2 (`docs/ops/snapshot-v2.md`): the files of this layout are
  uploaded as blake3-addressed blobs and restored without re-indexing.
- Index templates and component templates are not persisted.
- No translog: writes since the last `_refresh` are lost on crash.
- Incremental writes after a reopen (or after any refresh) rebuild the
  index in memory; an append path on top of sealed segments is needed
  for a write-heavy workload.
- Id maps are rewritten whole when they change (append-only layout to
  make refreshes O(new docs)).
- Proof at 29 M under the production caps (time to first query, RSS).

## Measurement (200 k synthetic documents, release build)

Local run, 2026-11-15, release `surch-api` binary (jemalloc), one
process per phase, production-like flags `SURCH_SOURCE_COMPRESS=1` (D1
blocks), `SURCH_POSTINGS_DISK=1`, `SURCH_FLUSH_BUDGET_BYTES=268435456`,
`SURCH_MERGE_FANIN=8`, `SURCH_MERGE_MAX_DOCS=7000000`,
`SURCH_DENSIFY_BUDGET_DOCS=1000000`. Corpus: 200 000 deces-shaped
documents (generated, matchID v2 mapping with `raw`/`autocomplete`
multi-fields), 20 `_bulk` chunks of 10 000, one `_refresh`. The restart
follows a `kill -9` of the server (no graceful shutdown). Single run,
no repetition: treat the build-time delta as indicative.

Since lot D0 (`plan/bulk-ingestion.md`), `SURCH_FLUSH_BUDGET_BYTES`
(256 MiB) and `SURCH_DENSIFY_BUDGET_DOCS` (1 000 000 docs) are code
defaults when unset, so the production memory behaviour no longer
depends on the deployment env carrying them. An explicit value
overrides the default; `0` disables the budget
(`SURCH_FLUSH_BUDGET_BYTES=0` keeps the index mono-segment,
`SURCH_DENSIFY_BUDGET_DOCS=0` drains the id-map overlay only at
`_refresh`).

Since lot M3, a full generation is sealed by a background thread, outside
the store lock. `SURCH_WRITER_SLOTS` sets how many write batches may insert
into one generation at the same time; unset, it is a quarter of the cores,
between 1 and 8. Writes that fill a generation while the previous one is not
published yet wait for it: they are slowed down, never rejected.

Since lot M6, the work of every index shares a few threads, started when there
is work and ended after 5 s without any: a quarter of the cores, between 2 and
8, for seals, folds and small merges; an eighth, between 1 and 4, for long
merges; 2 for the `fsync`s done ahead of the commits. Their number does not
depend on the number of indices.

`SURCH_INDEXING_BUFFER_BYTES` (1 GiB when unset) bounds the postings of the
writes that are not published yet, over all the indices. Past it, the largest
open generations are closed and published first, so writes may become visible
before the refresh interval ends. A write waits for the seals one second at
most, and is never rejected. The other parts of a pending write (columns, id
maps, history) are not counted.

An index nobody writes to for 5 s publishes its pending writes, then drops its
writer state. With `refresh_interval: -1` its writes stay pending, and in
memory, until a request asks for them.

`source.dat` reserves disk ahead of the writes, by steps that grow with the
file: nothing for an empty index, 64 KiB pieces for a small one, at most 64 MiB
past what a large one holds. The unused end is given back when the index is
idle and at each commit. When the disk is full, a write that has no room fails
with a 500 `i_o_exception` and changes nothing; the documents acknowledged
before it stay, and so does the last commit. On a file system that cannot
reserve (`posix_fallocate` answers `EINVAL` or `EOPNOTSUPP`; one warning in the
log), the full disk is only seen when a block is written: the documents of that
block were acknowledged, they stay readable in memory, and commits fail until
there is room. In both cases a block whose write failed is written again further
on, and leaves a hole of its size in `source.dat`, never read.

Replay: `ROOT=<scratch dir> scripts/bench/l6-persistence-200k.sh
<release surch-api binary> <mapping.json>` (bash + awk only; `ROOT` is
wiped).

| Metric | In-memory (no data dir) | `SURCH_DATA_DIR` |
|---|---|---|
| Build: 20 bulks + `_refresh` | 3 356 ms | 3 606 ms (+7 %, includes the commit) |
| Persisted size (`du`, apparent / allocated) | — | 47.3 MB / 45.2 MiB, 8 files |
| ↳ `seg-*.pst` / `seg-*.seg` / `seg-*.sub` | — | 24.4 MB / 6.8 MB / 4.2 MB |
| ↳ `source.dat` / `ids-*.ids` / `meta-*.meta` | — | 7.9 MB / 4.0 MB / 24 KB |
| Restart (`exec` → first `_search` answered), full blake3 verification | (re-index: 3.4 s + client time) | 46 ms |
| RSS after build (after `_refresh` purge) / peak | 57.2 MiB / 382 MiB | 57.3 MiB / 391 MiB |
| RSS right after reopen / peak | — | 30.8 MiB / 30.8 MiB |
| RSS after the 6-query battery (aggs, sort on `NOM.raw`, fuzzy) | — | before restart 291 MiB, after reopen 268 MiB |
| Responses (6 queries, `took` excepted) | identical to persisted | identical before / after restart |

The reopen reads no posting and analyses no document: resident memory
right after reopen is the FSTs, id maps, norms and roaring side tables
only, and it grows with the queries the same way it does on a freshly
built index. Not measured here: the 29 M production scale (L6 proof
item), repeated runs, a cold page cache.
