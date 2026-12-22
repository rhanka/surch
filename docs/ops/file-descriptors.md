# File descriptors

Every open file and every connection of a process counts against its limit of
open files (`RLIMIT_NOFILE`). Linux gives a process a soft limit, often 1 024,
that it may raise up to the hard one, often 1 048 576.

Surch does not raise its limit by itself: `std` cannot, and the project takes
neither new `unsafe` code nor a new dependency for it. It logs one warning when
it starts under a soft limit below 65 535, with the number of small indices that
limit leaves room for.

## What an index holds open

| What | Files |
|---|---|
| `_source` | 1 per index, opened by its first write or commit |
| Postings and sub-field columns, 256 KiB or less | none of their own: the segments of all the indices share files of 4 MiB |
| Postings and sub-field columns, more than 256 KiB | 1 each, per segment |
| Prefixes, after a restart, with `SURCH_PREFIX_DISK=1` | none up to 256 KiB (read into memory), else 1 per index |
| Ids, after a restart, with `SURCH_IDMAP_DISK=1`, until the first write | none up to 256 KiB (read into memory), else 1 per index |

A small idle index thus holds one file, before and after a restart. A large one
holds up to three, and up to two per segment. A shared file is deleted as soon as it is
created, so `ls` and `du` do not show it; it takes disk space until the last
segment in it is gone or the process ends. `lsof +L1` lists it.

A commit, a merge or a snapshot opens a few more files for a moment.

## Raising the limit

- systemd, in the unit: `LimitNOFILE=65535`
- Docker: `docker run --ulimit nofile=65535:65535 …`, or in a compose file:

  ```yaml
  ulimits:
    nofile:
      soft: 65535
      hard: 65535
  ```

- Kubernetes: a pod has no field for it. It inherits the limit of the container
  runtime of its node: `LimitNOFILE` in the systemd unit of containerd or CRI-O.
  Check it from a pod: `cat /proc/1/limits`.
- A shell: `ulimit -n 65535` before starting the server.

`grep 'open files' /proc/<pid>/limits` shows the limit of a running server, and
`ls /proc/<pid>/fd | wc -l` what it uses.

## Without a descriptor left (`EMFILE`)

| Operation | What happens |
|---|---|
| Write to an index that was written before | accepted |
| First write to an index | refused, `5xx` per document |
| Search | works: it opens no file |
| Seal of a segment | keeps the bytes in memory, with a warning |
| Merge, larger than 256 KiB | fails, and is tried again after 1 s, then after twice as long each time, up to 60 s; the index refuses commits until it succeeds |
| Background sync | fails, and is tried again; the commit does it otherwise |
| Commit (`_refresh`, settings, mapping) | refused, `5xx`; the previous one stays |
| Creation or deletion of an index, change of an alias | refused, `5xx`, nothing changed |

Nothing stays refused: the same request works as soon as descriptors are free,
or, after a failed merge, once the merge is tried again (60 s at most).
A failed `fsync` is another matter, see [persistence.md](persistence.md): the
index then refuses commits until a restart. A file that cannot be opened is not
one.

`crates/surch-api/tests/file_descriptors.rs` runs each of these operations with
0, 1, 2… descriptors left.
