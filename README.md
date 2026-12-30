# Surch

Surch is being rebuilt as a Rust port of OpenSearch plus Lucene behavior.

The previous prototype has been archived under `archive/legacy-prototype/`. The active workspace is intentionally blank and will grow through upstream-traceable parity tickets.

## Current Status

- Agentic governance: `AGENTS.md`
- Planning baseline: `PLAN.md`
- Branch/lane plans: `plan/*.md`
- Historical portage execution plan:
  `plan/00_AUTONOMOUS_PORTAGE_EXECUTION.md`
- Upstream references and engram reports: `docs/portage/`

Compatibility is not claimed until golden tests prove it against the pinned OpenSearch and Lucene references.

## Search execution

`_search`, `_count`, `_msearch`, and scroll pages share one dedicated
search pool. HTTP searches hydrate results on their assigned worker,
including when `SURCH_SOURCE_FETCH_PARALLEL` is enabled for in-process
callers.

| Environment variable | Default |
| --- | --- |
| `SURCH_SEARCH_THREADS` | Available CPU budget, rounded down to at least one worker. On Linux this accounts for CPU affinity and cgroup quota. |
| `SURCH_SEARCH_QUEUE_CAPACITY` | 1000 waiting HTTP requests. Each `_msearch` counts as one request. Set `0` to reject requests that cannot start immediately. |
| `SURCH_SEARCH_QUEUE_BYTES` | 64 MiB shared by waiting unit request bodies and admitted `_msearch` bodies. |
| `SURCH_SEARCH_QUEUE_MAX_WAIT_MS` | 60000. Longest wait before a worker is assigned. Set `0` for no limit. |
| `SURCH_SEARCH_MAX_DURATION_MS` | 60000. Longest time one search runs on its worker, queue wait excluded. Set `0` for no limit. |
| `SURCH_SEARCH_MEMORY_LIMIT_BYTES` | 512 MiB. Heap one search may hold on its worker; past it the search is cancelled with HTTP 429 `circuit_breaking_exception`. Set `0` for no limit. |

A search runs for the shorter of its own `timeout` and
`SURCH_SEARCH_MAX_DURATION_MS`. Past its `timeout` it returns partial results
with `timed_out: true`. Past the server limit it is cancelled and returns HTTP
504 with `timeout_exception`, and `surch_search_cancelled_total` counts it
under `cause="server_deadline"`. Items of an `_msearch` are limited one by one.

Invalid values use the defaults. Unit requests and batches take turns on the
workers, with FIFO order for waiting unit requests and for waiting envelopes.
Requests that exceed a queue limit return HTTP 429 with
`es_rejected_execution_exception` and the applicable limit. A client that
disconnects during the wait frees its slot and reserved bytes. A unit
request that starts immediately uses no queue bytes.

The executor admits each `_msearch` envelope as a whole and reserves the last
waiting slot for unit requests. The NDJSON body is charged until its last child
finishes or is cancelled. With `W` workers, at most
`min(2 × W, W + max(queue capacity − 1, 0))` envelopes are open at once.
An open envelope submits at most `min(max_concurrent_searches, 2 × W)`
children at a time. Its children wait for workers under the envelope's
reservation, including during graceful shutdown. `max_concurrent_searches`
must be positive and defaults to `min(W, 10)`.

Surch counts HTTP requests toward the queue capacity of 1000. Elasticsearch
8.6 counts shard searches toward `thread_pool.search.queue_size`.

A scroll page refused or dropped while waiting leaves its cursor available
for retry. Waiting leaves the context's expiry unchanged. If the context
expires first, the page returns HTTP 404 with
`search_context_missing_exception`. With the default wait limit, use
`scroll=2m` or longer for workloads with a long queue.

Each waiting request usually holds a connection and a file descriptor. Keep
`RLIMIT_NOFILE` above the queue capacity plus the open index files.
See [file descriptor sizing](docs/ops/file-descriptors.md).

On SIGTERM or SIGINT, waiting and newly submitted requests receive HTTP 429
with `server is shutting down`. Searches that already have a worker and
the children of open envelopes finish normally.

`took` measures elapsed milliseconds from submission through processing,
including admission wait for `_search` (including cache hits) and scroll
pages. The `_msearch` envelope includes its admission wait, parsing and
all child work. Each item measures from its own submission. `_count`
returns the count and shard metadata. Queue depth, wait, rejections,
active searches, and execution duration are available from
`/_prometheus_metrics`. The queue wait histogram covers jobs that start
on a worker, including `_msearch` children. Refusals and abandonments in the
queue are counted in `surch_search_rejected_total` and
`surch_search_queue_abandoned_total`.

## Bulk admission

A fixed number of `_bulk` requests are applied at once. The next ones wait
in a FIFO queue and `took` includes that wait. Single-document writes do not
go through it.

| Environment variable | Default |
| --- | --- |
| `SURCH_BULK_THREADS` | Available CPU budget, as for `SURCH_SEARCH_THREADS`. |
| `SURCH_BULK_QUEUE_CAPACITY` | 10000 waiting requests. Set `0` to reject whenever all slots are taken. |
| `SURCH_BULK_QUEUE_BYTES` | 256 MiB of waiting request bodies. |

Invalid values use the defaults. A request is rejected only if all slots are
taken and the queue is past one of its two limits. Nothing of it is written:
the answer is HTTP 200 with `errors: true`, and each valid item has `status: 429`
and `error.type: es_rejected_execution_exception`, as when the write thread
pool of Elasticsearch is full. Clients that check only the HTTP status must
read `errors`. Dropping a waiting request frees its place and its bytes, and
none of it is written. Slots, queue, wait and rejections are available from
`/_prometheus_metrics` (`surch_bulk_*`).

## Workspace

```text
crates/
  surch-types/
  surch-analysis/
  surch-codec/
  surch-store/
  surch-index/
  surch-search/
  surch-api/
```

## Development

```bash
cargo test --workspace
cargo fmt --all
cargo clippy --workspace --all-targets --all-features
```

## Portage Rule

Every feature starts from an upstream reference and a golden parity test:

- upstream repository, commit, file, class, method or REST spec
- owner subagent
- allowed and forbidden paths
- failing Surch test before implementation
- passing oracle against upstream or recorded fixture
- verification gates

## Verifying releases

Use the [release runbook](docs/ops/release-verification.md) to verify
the exact version and deploy the verified image digest. Obtain the
maintainer's minisign public key independently first. The checked-in
placeholder blocks production releases.

```bash
scripts/verify-release.sh v1.2.3
```

The full check covers the five server archives, signed checksums,
manifest, keyless cosign signature and CycloneDX attestation. The SBOM
describes Cargo dependencies for `surch-api` across targets. Base image
packages have separate attestations.

## License

Apache-2.0
