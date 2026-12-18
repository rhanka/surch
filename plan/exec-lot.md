# Search Execution Plan

- Primary track: A - perf / optimisation. Track E supports the open-load
  VM qualification.
- Branch: `main` through A3b (`1c965ad`). The latest merged branches
  were `exec-a2-cancel`, `lifecycle-a3` and `scroll-writes-a3b`.
- Ownership: APIServer owns HTTP admission, `_msearch` and scroll.
  SearchEngine owns cancellation points. The matchID session owns paired
  VM execution.

## Finality

Keep search execution and memory bounded under concurrent HTTP load
while preserving Elasticsearch response and timing semantics.

## Scope

Search executor admission, waiting work, per-item execution, cancellation,
scroll, cache publication and open-load qualification.

## Out of scope

CPU optimisations and the Elasticsearch throughput or cost targets are
tracked in [cpu-per-request.md](cpu-per-request.md). Snapshot and reload
work is tracked in [mvp-matchid.md](mvp-matchid.md).

## Lots

- [x] E1 and E2, PR #36 (`3159c71`): bounded search executor and admission
  queue, Elasticsearch-compatible HTTP 429 on rejected admission, and
  abandoned queued searches dropped.
- [x] Merge fix `47f387d` reconciles PRs #35 and #36 by setting the
  `bounded_search` initializer.
- [x] E8a, PR #38 (`a7c9e56`): `_msearch` items run as bounded parallel
  child jobs with `max_concurrent_searches` and the Elasticsearch 7
  default. Item admission can return 429 inside a 200 response envelope.
  Envelope admission can return HTTP 429. Waiting envelopes count
  toward both count and byte limits. A slot for single searches is
  protected at any configured capacity. `took` includes queue wait as in
  Elasticsearch 7, closing the PR #36 follow-up.
- [x] E3–E6 (A2). Check cancellation during expansion, postings decode,
  scoring, aggregation collection and hydration. Cancelling an
  `_msearch` parent also cancels its children.
- [x] E7 (A2). A client disconnect or internal deadline aborts execution
  without returning an incomplete result as a success. For an explicit
  Elasticsearch `timeout`, the URL overrides the body and `-1` disables
  the timeout. Partial responses carry `timed_out: true`, lower-bound
  totals (`relation: gte`) and requested aggregations. They are never
  cached. Scrolls ignore query timeouts as in ES 8.6.1.
- [x] E8b (A3). Scroll readers pin O(1) snapshots that share sealed
  generations. Admission limits both context count and pinned bytes.
  Expiry, clear-scroll and missing-context 404s follow ES 8.6.1.
- [x] E9 (A3). Per-index generation tokens prevent a stale result from
  entering the cache after refresh. Publication also arbitrates races
  with client disconnects. The executor contains job panics and drains
  to zero outstanding jobs.
- [x] A3b. Open scrolls never block writes or cause write 429s. Writes
  honour `refresh=true` and `refresh=wait_for`. A new scroll sees the
  same state as a concurrent `_search`. Writers stay private after
  refresh and retain no generation without readers. Deltas are bounded.
  Admission charges only retained bytes and keeps the 8 GiB floor.
- [ ] E10: qualify the executor under open load, including the bulk CSV
  `_msearch` mix in the [next matchID VM run](mvp-matchid.md#december-performance-qualification).

## Gates

- [x] E1, E2 and E8a review evidence covers bounded admission, dropping
  abandoned queued searches, envelope and item overload responses,
  and queue-inclusive `took`.
- [x] Verify cancellation and timeout behaviour, including the ES 8.6.1
  scroll exemption, and check cursor expiry and cleanup.
- [ ] Measure RSS and scroll admission on full-scale `deces` on the
  matchID VM with A3b present. Track this under [E1](finalisation.md#ordered-lots).
- [ ] Report per-route p95, parity and OOM results under open load using
  the shared gates in [cpu-per-request.md](cpu-per-request.md#gates).
  The matchID VM hosts E10. The local bench volume was deleted on
  2026-12-18 at the disk threshold. Parity checks now rely on
  `es-oracle` and the matchID VM.

## Evidence and merge status

- [x] PR #36 merged to `main` after its review fix. Its GPT closure
  check subsequently returned GO.
- [x] `47f387d` is on `main` as the semantic merge fix.
- [x] PR #38 merged to `main` on GPT review GO after three rounds.
- [x] A2 merged in PR #62 (`d328736`). Muse returned NO-GO then GO.
  `es-oracle` passed. Microbenchmarks showed no measurable overhead
  from the cancellation checks.
- [x] A3 merged in PR #65 (`30c85e8`). Claude returned NO-GO on P1
  memory findings, then GO after fixes. `es-oracle` passed.
- [x] A3b merged in PR #66 (`1c965ad`) with crash-recovery tests.
  Claude returned NO-GO then GO. `es-oracle` passed. Local RSS rose
  from 64.7 MiB to 70.4 MiB with 500 open scrolls.
