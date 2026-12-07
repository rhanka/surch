# Persisted volume of the 28.9 M deces index (matchID question 3)

matchID asked why the persisted surch volume is 10 277 MiB when the
Elasticsearch 8.6.1 data directory of the same corpus is about 7 000 MiB.
This note breaks the surch side down and lists what is already known to
shrink it. The ES side is a `source-gap`: no per-field ES breakdown
(`_disk_usage`) exists for the 28.9 M index; matchID decided on
2026-12-06 not to run ES at 28.9 M before the candidate VM run.

## Measurement

Docker volume `surch-capsearch`, written by `dk-index.sh` with a pre-M1
image (bulk of the 28 917 511 deces documents, disk-backed postings,
`SURCH_POSTINGS_DISK=1`), listed on 2026-12-07 with
`find /v -type f -printf "%s %p\n"` from a read-only mount.

| File kind | Content (`document_index/persist.rs`) | MiB | Share |
|---|---|---:|---:|
| `seg-*.pst` (8) | postings: FoR payloads, block directories, term entries | 3 510 | 34 % |
| `source.dat` | stored `_source` of every document | 2 452 | 24 % |
| `seg-*.seg` (9) | resident state: live docs, BM25 length stats (norms), term dictionaries (FST, CSR channels, roaring side tables, P2 digests), sub-field column descriptors | 1 947 | 19 % |
| `seg-*.sub` (8) | spilled sub-field columns (`NOM.raw`, ...) | 992 | 10 % |
| `ids-*.ids` | `_id` -> internal id FST, internal id -> `_id`, packed `_source` slots | 706 | 7 % |
| `meta-*.meta` | mapping, settings, counters, `_source` block directory, `index_prefixes` side postings (`DATE_*` prefixes of 4-6 chars) | 668 | 6 % |
| **Total** | 31 files | **10 275** | 100 % |

The total matches the 10 277 MiB matchID reported.

## Known reductions

- **Roaring side tables (memory lot M1, merged `3599908`).** Disk mode
  no longer builds them, and their only readers take the disk variants
  first. A segment written by the current code carries none; this volume,
  written before M1, still stores them in its `.seg` files. At reopen M1
  measured -743 MB of anonymous memory, the resident size of those tables;
  their on-disk share of the 1 947 MiB of `.seg` is expected to be of the
  same order and disappears at the next reindex. Not yet measured on disk.
- **Norms of fields that disable them (memory lot M2, planned).** About
  -528 MB of resident columns in the M2 estimate; the on-disk effect is
  not measured.

## Open-time read amplification

Reopening this volume under the 4608 MiB cap reads 31-33 GB from disk
(cgroup `io.stat`, `dk-link-phases.sh`), about three times the volume,
and takes 114-189 s. After the open, a 100-row bulk-link pass reads
nothing more from disk. The cause (integrity verification pass, decode
pass, page cache re-reads under the cap) is not diagnosed yet; it bears on
the restart time, not on the volume size.

## Not covered

- ES per-field disk usage at 28.9 M (`source-gap`), hence no per-component
  comparison.
- The `_source` codec of `source.dat` against the ES stored-fields codec
  (`index.codec` of the matchID index is `unknown` here).
- Sizes after a reindex with the current code (needs a 28.9 M reindex).
