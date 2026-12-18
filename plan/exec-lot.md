# Search Execution Plan

- Primary track: A - perf / optimisation. Track E supports the open-load
  VM qualification.
- Branch: `main` for merged lots from `exec-pool` and `e8-msearch`.
  A2 is in review on `exec-a2-cancel` (PR #62).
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
- [ ] E3–E6: add cancellation points.
- [ ] E7: handle HTTP disconnect and Elasticsearch timeout semantics.
- [ ] E8b: unify scroll execution.
- [ ] E9: implement cache publication.
- [ ] E10: qualify the executor under open load, including the bulk CSV
  `_msearch` mix in the [next matchID VM run](mvp-matchid.md#december-performance-qualification).

## Gates

- [x] E1, E2 and E8a review evidence covers bounded admission, dropping
  abandoned queued searches, envelope and item overload responses,
  and queue-inclusive `took`.
- [ ] Verify cancellation and timing semantics against Elasticsearch
  for the remaining execution paths.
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
- [ ] PR #62 is in review for cooperative cancellation and Elasticsearch
  timeout semantics. E3–E7, E8b, E9 and E10 remain open.
