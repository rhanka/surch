# BAN OpenSearch Bench Scripts

Shell-only lifecycle helpers for a local single-node OpenSearch used by the BAN demo.

```sh
scripts/bench/opensearch-start.sh
scripts/bench/opensearch-wait.sh
scripts/bench/opensearch-cleanup.sh
scripts/bench/opensearch-stop.sh
```

Defaults:

- `OPENSEARCH_URL=http://127.0.0.1:9200`
- `OPENSEARCH_PORT=9200`
- `OPENSEARCH_IMAGE=opensearchproject/opensearch:2.17.1`
- `OPENSEARCH_HEAP=512m`
- `OPENSEARCH_CONTAINER_NAME=surch-ban-opensearch`
- `OPENSEARCH_BAN_INDEX=ban_addresses`

The container runs with `discovery.type=single-node`, a fixed heap, and OpenSearch security disabled for local demo use.

Safety notes:

- `opensearch-stop.sh` only stops/removes a dedicated container name prefixed with `surch-` or `surch_`.
- `opensearch-cleanup.sh` only deletes a dedicated BAN/Surch index name prefixed with `ban-`, `ban_`, `surch-`, or `surch_`.
- `ban-http-smoke.sh` resets only the dedicated `ban_tiny` smoke index on Surch and OpenSearch.
- No Python is used.

## BAN HTTP Smoke

`ban-http-smoke.sh` is a manual shell/curl parity smoke for the committed
3-document BAN fixture. It does not produce benchmark timings and must not be
treated as the future measured `ban-http-bench` result.

Prerequisites:

- Surch API running on `http://127.0.0.1:7700`, for example:

  ```sh
  SURCH_PORT=7700 cargo run -p surch-api --release
  ```

- OpenSearch running on `http://127.0.0.1:9200`, for example:

  ```sh
  scripts/bench/opensearch-start.sh
  scripts/bench/opensearch-wait.sh
  ```

Run:

```sh
scripts/bench/ban-http-smoke.sh
```

Environment variables:

- `SURCH_URL`: Surch API base URL; default `http://127.0.0.1:7700`.
- `OPENSEARCH_URL`: OpenSearch base URL; default `http://127.0.0.1:9200`.
- `BAN_HTTP_DATASET`: NDJSON fixture path; default
  `tests/opensearch_compat/oracle/datasets/ban/ban_tiny.ndjson`.
- `BAN_HTTP_TIMEOUT`: per-request curl timeout in seconds; default `10`.

The smoke checks both engines, deletes/recreates only `ban_tiny`, loads the
NDJSON through `_bulk`, refreshes `ban_tiny`, and verifies `_count == 3`.

## Symmetric HTTP Benchmark Runbook

These scripts manage only the OpenSearch side. For a publishable Surch vs
OpenSearch benchmark, Surch must also run as an HTTP server; do not compare
OpenSearch HTTP timings with the current in-process `ban-bench` timings.

Prerequisites:

- release Surch API server in a separate terminal:

  ```sh
  SURCH_PORT=7700 cargo run -p surch-api --release
  ```

- local OpenSearch node:

  ```sh
  scripts/bench/opensearch-start.sh
  scripts/bench/opensearch-wait.sh
  ```

- pinned BAN smoke fixture and oracle:

  ```sh
  DATASET=tests/opensearch_compat/oracle/datasets/ban/ban_tiny.ndjson
  ORACLE=tests/opensearch_compat/oracle/replays/ban_tiny_http_bench.json
  SURCH_URL=http://127.0.0.1:7700
  OPENSEARCH_URL=http://127.0.0.1:9200
  ```

Before each measured run, reset the benchmark index on both engines:

```sh
OPENSEARCH_BAN_INDEX=ban_tiny scripts/bench/opensearch-cleanup.sh
curl -fsS -X DELETE "$SURCH_URL/ban_tiny" >/dev/null || true
```

The Rust-only benchmark command is implemented in `surch-demo` and executes the
same HTTP load/refresh/oracle/query sequence against Surch and OpenSearch. Use
`--dry-run` only when you want to print the plan without sending HTTP requests.

```sh
cargo run -p surch-demo --release -- ban-http-bench \
  --surch-url "$SURCH_URL" \
  --opensearch-url "$OPENSEARCH_URL" \
  --dataset "$DATASET" \
  --oracle "$ORACLE" \
  --warmup 100 \
  --timeout-seconds 30 \
  --iterations 1000 \
  --report docs/poc/reports/ban-http-$(git rev-parse --short HEAD).json
```

Publication guardrails:

- same dataset bytes, index name, query bodies, warmup, iterations, timeout,
  and persistent HTTP/1.1 client code for both engines;
- reject the run if oracle validation fails for either engine;
- report ingestion status/latency/docs/s/bytes/s and query
  status/p50/p95/p99/raw samples/error counts/total hits/top-hit IDs per
  operation;
- label `ban_tiny` as a 3-document smoke benchmark;
- publish side-by-side per-operation numbers only, not a single global ratio.

For bounded official BAN samples, generate local NDJSON under `target/ban-bench`
with the Rust converter and keep the data out of git:

```sh
mkdir -p target/ban-bench
gzip -dc demo/data/ban/adresses-75.csv.gz | sed -n '1,101p' \
  > target/ban-bench/ban-paris-100.csv
cargo run -p opensearch-oracle --bin ban-to-ndjson -- \
  --input target/ban-bench/ban-paris-100.csv \
  --output target/ban-bench/ban-paris-100.ndjson \
  --index ban_paris_100 \
  --limit 100
```

## Bulk Ingestion Acceptance

`bulk-acceptance.ts` runs the open gates of
[plan/bulk-ingestion.md](../../plan/bulk-ingestion.md) ("Owner-accepted open
gates", and M7 with the G1-G6 matrix) on a dedicated 32-vCPU VM. It needs git,
the Rust toolchain, Node 22 and `tsx`. One command, from a clone of the repo:

```sh
tsx scripts/bench/bulk-acceptance.ts --out ~/acceptance --candidate <rev>
```

It builds the candidate (default `HEAD`) and Lot C (`254f226`, which has the
modes of `bulk_bench` the comparison needs), runs the cells one at a time, and
writes `summary.json`, `summary.md` and the raw output of each cell.

| Exit | Meaning |
|---|---|
| 0 | full run, every gate MET |
| 1 | at least one gate NOT MET |
| 2 | usage, or `--out` not empty |
| 3 | INVALID: host, build, cell or measure |
| 4 | smoke run where all was measured; accepts nothing |

- INVALID covers a missing or zero measure, a percentile without samples, an
  empty page, a refused request, a retry or a latency at the client timeout, a
  wrong count, a panic, a busy host, and two builds that are the same file.
- A gate over several runs holds only if each run meets it.
- Peak RSS and idle memory are read from `surch-api` (jemalloc), loaded over
  HTTP by other processes. `bulk_bench` uses glibc malloc and holds its corpus.
- `--profile smoke` checks the plumbing on the machine, with the same binaries.
- `--candidate-dir D --baseline-dir D` take built binaries: `bulk_bench`,
  `surch-api` and a `COMMIT` file with the full commit id.
- `--evaluate DIR` computes the summary again from the raw files.
- Every open item (`- [ ]`) of the plan is answered by a gate or declared in
  `NOT_COVERED` (`OPEN_ITEMS` in `bulk-acceptance-gates.ts`). An item that is
  neither, or whose threshold changed, makes the run INVALID before any cell.
- Not covered, and listed in each summary: the real-data production replay and
  the ES-oracle parity of M7, and the gates that need a build or a measure this
  run does not have (M3, M4, ES, health endpoint, reopen, writer scaling).

Tests, without an engine or a compilation:

```sh
tsx --test scripts/bench/bulk-acceptance*.test.ts
```

## Fail-closed qualification (B1)

The bench scripts reject invalid runs instead of reporting numbers for
them (plan/finalisation.md, lot B1):

- `run-pair.sh` records each leg's exit code in the pair JSON
  (`valid`/`verdict`) and exits non-zero unless both legs exit 0 and both
  outputs are non-empty reports with their `## ` header
  (`lib-pair-validate.sh`).
- `artillery-replay.sh` (open load) accounts every offered request per
  phase (`offered`/`completed`/`errors`/`timeouts`); HTTP errors and
  curl timeouts (`REQUEST_TIMEOUT_S`, default 30 s) fail the run. A
  `_bulk` response with item errors, or an index whose `_count` is not
  > 0 (after the bulk and with `SKIP_BULK=1` alike), fails before any
  measured phase. A phase where no response carries a hit (`nonempty=0`)
  fails the run.
- `deces-backend-load.ts` counts offered requests at dispatch (warm-up
  included), aborts requests past `--timeout-ms` as counted timeouts,
  validates link chunks at exactly 50 rows, and reports nonempty pages
  separately from offered/completed rows.
- `rss-sample.sh` measures CPU once per concurrent window
  (`utime+stime+cutime+cstime` delta in the `surch.bench.rss.v1`
  envelope); a pid dying mid-window writes `"complete":false` and exits 2.
- The NDCG scripts (`scifact-ndcg.sh`, `trec-covid-ndcg.sh`,
  `beir-ndcg.sh`) fail on bulk item errors, `_count` mismatch, missing
  query text, unprocessed queries, and per-request timeouts
  (`BENCH_HTTP_TIMEOUT`, default 120 s); empty result pages are counted
  and reported (`empty_pages=`) instead of dropped.
- `bench.sh` / `insee-bench.sh` / `insee-bench-multi.sh` run under
  `set -euo pipefail` and fail on bulk item errors or a zero `_count`.

Regression tests (fake curl shims + local stubs only, no engine build
or container):

```sh
bash scripts/bench/tests/fail-closed.sh
```

## Final protocol, Surch against Elasticsearch

`proto-final/` assembles the series of the single final protocol on the
dataprep index (29,357,141 documents exactly) restored from its snapshots,
one engine after the other on one machine, and gives one verdict per
target: `MET`, `NOT_MET`, `INVALID` or `NOT_COVERED`.

| File | Holds |
|---|---|
| `gates.mjs` | frozen versions, limits and count; the 18 targets; the verdicts |
| `plan.mjs` | order of the steps, commands, pinned sha256 of the matchID series |
| `evidence.mjs` | reads the raw files; rules that make a phase or the run INVALID |
| `proto-final.mjs` | command line and orchestration |

It is plain `.mjs`: the measuring machine needs node 22 and docker, no tsx.
The series are not copied. They are read from
`matchID/packages/engine-bench/campaign` (`--series`), and a file whose
sha256 is not the pinned one is refused.

```sh
# The plan and the gates. Nothing is started.
node scripts/bench/proto-final/proto-final.mjs --dry-run

# Stage B, as root, on a machine that holds nothing else.
node scripts/bench/proto-final/proto-final.mjs --run --out DIR --series DIR \
  --bodies FILE --extra FILE --pack DIR --salt FILE \
  --es-repository es-repo.json --es-snapshot NAME \
  --surch-repository surch-repo.json --surch-snapshot NAME \
  --created-at ISO --expires-at ISO [--stage-a DIR]

# After the upload and the deletion of the machine.
node scripts/bench/proto-final/proto-final.mjs --evaluate DIR --chronology chronology.json
```

- `--bodies`, `--extra`, `--pack` and `--salt` are the private inputs of the
  series; `--*-repository` is the body of `PUT /_snapshot/<name>`. The files
  given by path must be `0600`. Their content is not copied to `--out`,
  printed or passed as an argument.
- Both images must be pulled by digest beforehand. `docker load` keeps no
  repository digest, and the run is then refused.
- `--expect-count`, `--surch-image`, `--surch-digest`, `--es-version`,
  `--cpus`, `--memory-bytes`, `--es-heap-bytes` and `--result-caches` default
  to the frozen values. Any other value is INVALID and starts nothing.
- `--rehearsal --expect-count N` runs the same steps on a small index. Its
  gates are NOT_COVERED at best: a rehearsal accepts nothing.
- `--stage-a DIR` is the directory of the indexing run (`indexing-surch*.json`,
  `surch-image.json`, `snapshot.json`, `sampler.ndjson`). Without it, the two
  indexing gates are NOT_COVERED.

`chronology.json` closes the run. While a date is missing, in stage B or in
stage A once `--stage-a` is given, the verdict of the run is INVALID (exit 3),
even when a target is missed. Every gate of the stage that is not dated is
INVALID too. A stage that is dated keeps its verdicts, by gate and by criterion.
The file is accepted once, so write it when both stages are deleted:

```json
{
  "stage_a": { "created_at": "", "started_at": "", "measure_started_at": "", "measure_ended_at": "",
               "uploaded_at": "", "server_deleted_at": "", "volume_deleted_at": "", "ip_deleted_at": "" },
  "stage_b": { "uploaded_at": "", "server_deleted_at": "", "volume_deleted_at": "", "ip_deleted_at": "" }
}
```

A ratio is never rounded: 1.98x is NOT_MET. Between 1.8x and 2.2x the
summary adds "within the noise margin", and the verdict does not change.
A series that fails is not run again.

### Parity of the replayed series

The lot and the real traffic are compared from the fingerprints of
`replay-run.mjs`. The ordered hash holds **the ids alone**, in their order. The
scores, to 9 decimals, are only in the multiset hash and in the cut-off hash.
Two pages are thus `same` when both page hashes are equal: same ids, same order
and same scores to 9 decimals. When status and total are equal and the pages
are not `same`:

| Pages | Runner without cut-off fields (pinned today) | Runner with cut-off fields |
|---|---|---|
| same documents and scores, another order | tie | tie if both cut-off hashes are non-null and equal, else INVALID |
| same ids in the same order, other scores | INVALID, never accepted in silence | as other documents, below |
| other documents, a page in state `full_page` | INVALID | INVALID, whatever the hashes |
| other documents, equal cut-off hashes | INVALID | tie at the page cut |
| other documents, different cut-off hashes | INVALID | real gap, NOT_MET |
| other documents, a cut-off null, missing or unknown | INVALID | INVALID |

- The pinned `replay-run.mjs` (matchID `2e152106`) publishes no cut-off. The
  version that does is refused until its sha256 is pinned in `plan.mjs`.
  Earlier outputs, stage A included, carry no cut-off and are read as before.
- One cut-off field in the output of either engine is enough: the fields are
  then required on both.
- Without cut-off fields, the tie on another order assumes that **both engines
  sort by decreasing score**. The fingerprints do not prove it. With them it is
  checked: the runner gives no cut-off hash to a page that is not sorted by
  decreasing score, a sort on a field included.
- `full_page` is a full page without a total: that more documents follow is
  likely, not proven. The rule for these batch requests without a total goes to
  the owner after the result of trial A; it is INVALID meanwhile. The
  captured rows of the CSV lot ask for no total: one full page with other
  documents or scores makes the parity of the lot INVALID, even with the
  corrected runner.
- Two definitions of a tie coexist. `replay-run.mjs` rounds the scores to 9
  decimals, in the multiset hash and in the cut-off hash; `i-parity.mjs`
  compares the raw scores (`===`). Two scores less than 1e-9 apart can be a tie
  for the lot and the traffic, and not for the 292 queries.
- The other way round, `i-parity.mjs` classes two pages with the same ids in the
  same order as `equal` whatever their scores, and the gate of the 292 queries
  accepts them (it publishes the largest relative score gap). The lot and the
  traffic are stricter on this point.

### Known limits and open questions

- **Digest of Elasticsearch**: matchID confirmed the pinned digest
  `sha256:159534b0…` on 2026-12-22 (inspect and pull by digest succeed, the
  manifest list is served with the same children).
- **Window of the search memory (5b)**: the whole life of the engine, its start
  and its stop included, with the same bounds for both engines. This is the
  reading of "the whole of stage B" (5.5b) by swarm, 2026-12-23 ("lecture du
  protocole par swarm, 23/12"). Leaving the start and the stop out would need
  the agreement of the owner before the measure.
  - The gate judges the highest `anon` reading of the sampler from
    `engine_started_at` (just before `docker run`) to `engine_stopped_at` (once
    `docker rm -f` has returned), the time between two steps included. The
    harness writes both dates in `raw/<engine>/engine.json`.
  - A date missing or out of order, or more than 10 s without a reading, the
    start and the stop included, makes the gate INVALID. A run recorded before
    these dates existed is INVALID on this gate: no narrower window replaces it.
  - The preparation before `docker run` (volume, `sync`, page cache) is outside:
    there is no container to read. The stop is a kill, for both engines: an
    orderly shutdown is not measured.
  - `memory.peak` is read just before the stop; it is published and not judged.
- **Completeness of the restore, not checked alike.** For Elasticsearch, an
  answer without `snapshot.shards.failed` stops the run. For Surch it is read as
  0, because no real answer of Surch has been seen by the harness yet. In the
  source of the frozen image the field is there, but always 0: a restore that
  fails is an HTTP error, which stops the run. What proves the restore of Surch
  is thus the HTTP status, the health of the index and the exact count.

To check in the rehearsal on real engines (`--rehearsal`), before any machine is
rented:

- [ ] Does Surch expose `snapshot.shards.failed` in the answer of `_restore`? If
      so, require it as for Elasticsearch.

Exit codes: `0` every target met, `1` a target missed by a valid measure,
`2` usage, `3` INVALID or NOT_COVERED somewhere, `4` rehearsal where
everything was measured.

Tests, on made-up outputs and a simulated machine (no engine, container or
network):

```sh
node --test scripts/bench/proto-final/*.test.mjs
```
