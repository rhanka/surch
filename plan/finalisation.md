# matchID release finalisation

## Finality

One reproducible Surch release must serve the unchanged matchID backend
and survive a monthly reload, restart and rollback. **Production cutover
is NO-GO** until all gates pass on the same frozen candidate and matchID
accepts the human report.

## Primary track, branch and ownership

Track B owns the qualification record. The docs lane tracks run L and
merges through `1c965ad` on `plans-a2-a3` (2026-12-18). Each lot below
has one primary track, given by its first letter. Module owners deliver
on separate branches targeting `main`. The matchID session owns the
backend, ephemeral VMs and deployment. The owner controls spend and cutover.

## Scope

Scope includes the emitted query and write shapes, CSV, the ES 8.6.1
behavioural oracle, ES7 wire compatibility in a separate suite, load,
durability and packaging. Exact cardinality is an accepted exception to
ES approximation. Boundary differences require evidence of a genuine tie.

## Out of scope

General ES coverage, distributed operation, a translog, general scripting,
unused scoring functions, historical replays and the paper are deferred.
Unsupported features that would change results require explicit refusal.

## Ordered lots

Each checkbox is one delivery. RED names the reproducer or failing
measurement. The gate specifies the proof to retain with the tested SHA.
File anchors refer to the design audit at `77f8027`, relative to
`crates/surch-api/src/` unless qualified. Shared edits in `search.rs`
and `state.rs` are serial. C1 followed A1 because both touched postings.

Independent packaging work can overlap oracle and benchmark work.
Build lots require targeted tests, formatting, Clippy, CI and one
independent cross-family review. Data integrity changes require a
correctness review. The workstation limits in [AGENTS.md](../AGENTS.md)
apply to each build.

Muse's subscription quota is exhausted until `2026-12-21T00:00Z`.
Claude performed the cross-family reviews for A3 and A3b. The
[execution plan](exec-lot.md#evidence-and-merge-status) records the
review verdicts, passing `es-oracle` checks and local measurements.

- [x] **B0 — Reconcile tracking.** Docs lane, `PLAN.md` and `plan/*.md`.
  RED — The previous plans listed merged changes as pending and mixed
  old experiments with current gates. Gate — match local merge subjects
  and SHAs to branch plans, distinguish historical runs from release
  evidence, verify links and count each delivery once in [PLAN.md](../PLAN.md).
- [ ] **B1 — Make qualification fail closed.** Benchmark lane, matchID
  `engine-bench/campaign/{h-legs,h-report,i-parity}.mjs` and Surch bench scripts.
  RED — Overlap batches, drop an item, enable caches and censor timed-out
  requests. The serial loop in `h-legs.mjs` lines 150–190 misses concurrency.
  Gate — detect every invalid run, account for all offered requests under
  open load and measure CPU once per concurrent window. Replay backend
  chunks of 50 at one and three envelopes in flight. Report nonempty pages
  separately from accepted CSV rows after `processStream.ts` lines 249–291.
  Update 2026-12-28: tranches T1/T2/T3 livrees et relues 2026-12-28,
  cloture sur resultats d'essai (checkbox stays unchecked until the
  2026-12-28 evening search-trial results are reviewed).
- [x] **D1 — Close oracle exclusions.** #4 APIServer, `crates/surch-demo/src/bin/b1_oracle.rs`
  lines 636–646, `tests/matchid_compat/` and `.github/workflows/es-oracle.yml`.
  PR #58 (`090cabd`) merged with Muse GO and green `es-oracle`. The
  oracle checks every `_msearch` item in order, limits exceptions to the
  affected comparison axes and requires a genuine tie for reordering or
  boundary substitutions. Mutation tests cover sort keys, source, item
  status and tie membership. Both real and dynamic mapping legs block
  on divergence. See the [oracle rules](../docs/wp-d-matchid/B1-phase-3-plan.md#current-gate-d1).
- [x] **A1 — Drive all-required should clauses from the cheapest side.**
  #3 SearchEngine, search, phase counters and postings, PR #55 (`6f21b85`).
  RED — Reproduce costly nested MSM under real wrappers, swapped and
  compound names, dense/rare pairs and inherited restrictions.
  Gate — exact results and lower release ABBA CPU. On kiri versus `77f8027`
  at 1 CPU and 28.9 M documents, CPU fell 33% for 292 generated `_msearch`
  bodies and 36% for nested MSM. Median and slow-26 were neutral, frozen
  Surch parity 920/920. E1 owns the VM verdict.
- [x] **C1 — Fail closed on segment merge faults (P0 integrity).**
  #1 StorageEngine, `crates/surch-index/src/postings.rs` lines 2406–2424
  and publication callers. RED — Corrupt a descriptor, payload or
  late block to reproduce silent replacement (`80bc3b3`). Gate — abort the
  cascade, publish no partial generation and reopen the prior generation
  unchanged. PR #56 merged into `main` at `61255bb`.
- [x] **D2 — Resolve observable compatibility gaps.** #4 APIServer then
  #3 SearchEngine, `document.rs`, `error.rs`, `search.rs` and `msearch.rs`.
  PR #59 (`b186880`) merged after two Muse review rounds and GO.
  GET includes `_type` outside ES8 product mode, consistent with writes,
  `_bulk` and `_mget`. Unknown sort options fail in document order.
  Surch applies `numeric_type` and `format` to supported sorts, including
  date reinterpretation, and explicitly rejects other combinations.
  Only unmapped fields trigger `unmapped_type` resolution. Surch rejects
  `_geo_distance` and `_script` sorts and non-empty `search_after`,
  `collapse`, `rescore`, `suggest` and `script_fields`. Fuzzy matching in
  `function_score` filters now respects expansion bounds.
  Evidence includes 906 tests and unchanged frozen Surch parity (920/920
  on 28.9 M documents). A keys-only comparison found no overlap between
  the refused features and 292 matchID `_msearch` bodies or 17,782
  production request shapes.
- [x] **A2 — Stop running work on cancellation.** #3 SearchEngine,
  PR #62 (`d328736`). Disconnects and internal deadlines abort work
  across all five search stages, including `_msearch` children. Explicit
  ES timeouts allow uncached partial results with lower-bound totals
  and aggregations. Scrolls are exempt from query timeouts.
- [x] **A3 — Complete request and cursor lifecycles.** #4 APIServer,
  PR #65 (`30c85e8`). Cache publication checks index generations and
  disconnects. The executor drains after job panics. Scrolls share
  sealed generations with limits on context count and pinned bytes.
- [x] **A3b — Keep writes available during scrolls.** #4 APIServer and
  #1 StorageEngine, PR #66 (`1c965ad`). Writes honour refresh policies
  while scrolls stay open. Private writers, bounded deltas and retained
  byte accounting limit memory growth. E1 owns full-scale measurement.
- [ ] **A4 — Decide the next CPU change from measurements.** #3 SearchEngine,
  `search_fuzzy_union.rs` lines 656–676, scoring or ordinal selection.
  Wait for per-route p95 from the D3 production-hour replay before
  choosing a change. Compare nested MSM and low-selectivity fuzzy
  shapes in K and L.
  Reproduce the largest remaining family. Compare two and three P1
  workers on CSV and count fold eligibility, probing regime,
  expansion cost, decoded blocks, temporary bytes, scoring and source reads.
  Gate — document a skip if targets hold. Otherwise demonstrate a whole-mix
  ABBA gain without memory or quality regression. Profile expansion reuse,
  restricted postings and repeated probes before ordinal top-K. Check
  composite pages separately. The 3.9 s vs ES 1.96 s gap is historical.
  See the [later local measurements](mvp-matchid.md#owner-replay).
- [x] **C2 — Bind release packaging to the tested build.** Packaging lane, `Dockerfile`,
  `docker-build.yml`, `release.yml`, `scripts/verify-release.sh` and Helm.
  PR #60 (`dec0ee3`) merged pinned base images, actions pinned by SHA,
  Rust 1.91.1 and one runtime digest bound to the tested build. The
  workflow verifies before publication and provides a dry run. SIGTERM
  drains requests and commits every index. Helm deploys persistent storage.
  Follow-up PR #63 (`8b1bacd`) limited image builds to native `linux/amd64`
  because emulating arm64 under QEMU pushed builds past one hour.
- [ ] **C2b — Unblock the first signed release.** The owner must replace
  the `surch.pub` placeholder with the minisign public key and configure
  the matching CI signing secret before the first tag. A dry run uses
  temporary keys. Retain the manifest and verifier transcript for the
  [release checks](../docs/ops/release-verification.md), including runtime
  and driver smoke tests, checksums, minisign, CycloneDX and cosign.
- [x] **C3a — Make recovery durable.** #1 StorageEngine, `persist.rs`,
  `snapshot_es/`, snapshot tests and the [recovery and rollback runbook](../docs/ops/recovery-rollback.md).
  PR #61 (`32d9ebe`) merged staged restores that fail closed and journal
  catalog changes durably. Restore verifies sealed payloads and cross-checks
  counts and aliases before publication. Searches continue during publication.
  Alias and index persistence errors reach callers, removals survive restart
  and garbage collection deletes only files owned by the recovery process.
  Local integration on `recovery-c3` (PR #61) merged `b186880` in `ff2550f`.
  Both Linux SIGTERM tests in `crates/surch-api/tests/persistence.rs` passed.
  Reopen preserved the restored alias and both unrefreshed writes. When a
  second restore could not publish `PENDING`, shutdown reported both failed
  commits and exited with status 1. Formatting and workspace Clippy passed.
  The API, index and codec suites passed 820, 244 and 76 tests respectively,
  with four ignored API benchmarks.
- [ ] **C3b — Measure recovery and rollback at full scale.** matchID ops,
  frozen release on the matchID VM. Compare 30×500 ingest against ES,
  requiring at least ES throughput, exact counts and zero item failures.
  Measure S3 size, time from restore to first query and restart time.
  Interrupt restore, corrupt a blob, simulate a crash during marker
  publication and test downgrade after META 5. Follow the procedure
  below and time rollback from the decision to a verified
  backend query (≤5 minutes).
- [ ] **E1 — Qualify the paired VM envelope.** matchID VM lane, campaign
  runner and diagnostics. RED — Saturate mixed traffic, inject disconnects,
  start cold and overload the queue. Gate — pass the protocol below with
  queue, throttling, `cpu.stat`, `io.stat`, `memory.events` and teardown
  evidence even on failure. Measure RSS and scroll admission on full-scale
  `deces` with A3b included. Include the 2 CPU / 2 GiB tier, enforce approved
  cost and time limits and preserve diagnostics before VM destruction.
- [ ] **D3 — Obtain release acceptance.** matchID integration lane, unchanged
  backend and release checklist. The read-only [owner replay](mvp-matchid.md#owner-replay)
  awaits matchID PR #155 and the production capture. Compare the frozen
  A3 image (`30c85e8`) with `6f21b85`. The replay excludes A3b writes.
  The wider acceptance gate covers search, ID, CSV, scroll,
  pagination, aggregates, version and readiness through restart, monthly
  reload and rollback. Gate — verify source, totals, sort values, score
  bits, `min_score`, `after_key`, errors, every `_msearch` item and accepted
  CSV rows against ES 8.6.1. Deliver the signed human acceptance report
  with exceptions and a separate owner cutover decision.
- [x] ES root identity in product-compat mode (elasticsearch-py 7.17 product check) — branch es-root-compat

## Gates and proofs

B1 and E1 require frozen route weights and numerical SLOs before testing,
at least three independent paired campaigns with alternating engine order,
demonstrable cache bypass and phase metrics off during verdict runs.
A SHA-indexed `summary.md` and machine report include workload hashes,
caps, cache evidence, p50/p95/p99/max per route, throughput, CPU, peak
and final RSS, errors and a verdict. Inconclusive intervals leave gates open.

The owner's “2× better than ES” criterion requires ≥2× maximum sustainable
throughput at equal CPU and RAM (path A) or ≤0.5× the priced minimum
qualifying ES envelope including vCPU and GiB (path B).
CSV independently requires ≥2× matched rows per CPU-second. Paired
confidence intervals must support the claimed thresholds. Every route
must have p95 ≤ ES with zero OOMs, zero unexplained differences and no
SciFact NDCG@10 or Recall@10 regression.

C3 and D3 require a verified independent copy of the previous volume before
any new image writes. The rehearsal covers offline build, explicit refresh,
snapshot, restore under a new name, verification, atomic alias swap and
explicit restore-marker refresh. It exercises the `elasticsearch:9200`
switch, Redis and `SURCH_ELASTIC_PRODUCT_COMPAT=1`. Rollback uses the old
image with its matching volume. ES stays hot for seven days and the old
generation remains available until acceptance. The drill covers routing
and the metrics endpoint discrepancy in [the swap guide](../docs/wp-d-matchid/swap-guide.md)
lines 79–159, [persistence](../docs/ops/persistence.md) and
[snapshot v2](../docs/ops/snapshot-v2.md).

## Baseline evidence and merge status

[CPU evidence](cpu-per-request.md#evidence) and the
[VM record](mvp-matchid.md#december-performance-qualification) separate
local replay from paired measurements. K used just 62 bodies for closed-loop
saturation. Its six serial CSV batches returned 263/292 nonempty pages
on both engines. Surch used 14.671 s vs ES 27.497 s, **1.87×, fail**.
Three nested-only batches used 8.511 s (58% of Surch CPU) vs ES 15.282 s.

Run L (`6f21b85`) met the `_msearch` target at 21.0 vs ES 9.5 matched
rows per CPU-second (**2.22×, pass**), using 12.51 vs 27.75 s CPU.
P1 saturation reached 3.12× ES. This supports path A. Sustainable
throughput, path B costs and concurrent CSV acceptance remain unverified.
The local benchmark volume was deleted on 2026-12-18 at the disk
threshold. Parity checks now rely on `es-oracle` and the matchID VM.

B0 merged in PR #57 (`b7c2c8b`). A1 merged in PR #55 (`6f21b85`).
C1 merged in PR #56 (`61255bb`) from `storage-merge-integrity` (`926a64a`).
Run L predates C1, D1, D2, C2 and C3. The release report must identify
the frozen candidate used for qualification.

**C1 review and tests.** Muse's cross-family review moved from NO-GO
to GO after four fixes.

- P0 — The missing-payload sentinel (`len == 0` and `count > 0`) aborts the merge.
- P1 — RAM and disk now share the same empty-term contract. A verified
  zero length and zero count contribute no postings.
- P1 — Each index retries after 1 second. Consecutive failures double
  the delay up to 60 seconds.
- P2 — `checked_sub` rejects inverted offsets.

CI passed. The passing test counts were 244 for `surch-index`, 76 for
`surch-codec` and 786 for `surch-api`. On the 28.9 M document benchmark
volume, parity with pre-merge `main` (`6f21b85`) stayed at 920/920.

## Dependency lock refresh 2026-12

Grouped Dependabot alert resolution (owner decision 2026-12-19, "PR
groupée Mistral"), Track C supply chain. Branch `deps-lock-refresh`
(base `main` `272c699`), patch/minor lock updates only. No Rust
`Cargo.toml` requirement changes; the only manifest change is the
demo `demo/package.json` vite patch-range floor.

- [x] Rust `Cargo.lock`: aws-smithy-json 0.62.5 -> 0.62.7,
  quinn-proto 0.11.14 -> 0.11.19, rustls 0.23.40 -> 0.23.46,
  cmov 0.5.3 -> 0.5.4, serde_with 3.20.0 -> 3.21.0, tar 0.4.45 -> 0.4.46
  (commit `7fdfa71`). The aws-smithy-json bump moved the aws-sdk family
  together (aws-config 1.8.16 -> 1.8.18, aws-sdk-s3 1.132.0 -> 1.137.0,
  aws-sdk-sts 1.103.0 -> 1.107.0, aws-smithy-runtime-api 1.12.0 ->
  1.12.3), all within existing requirements. New transitive crates
  pulled in by that move: aws-smithy-schema 0.1.0, arc-swap 1.9.5,
  rand_pcg 0.10.3. rustls pulled aws-lc-rs 1.16.3 -> 1.20.0 and
  rustls-webpki 0.103.13 -> 0.103.17.
  Gates (round 1, local default toolchain 1.96.0): `cargo build
  --locked --workspace` OK, `cargo test --locked --workspace -j 1`
  1530 passed / 0 failed / 6 ignored, `cargo clippy --locked
  --workspace --all-targets -- -D warnings` OK, all under the
  guarded lane (flock + systemd-run MemoryMax=8G + ionice -c3
  nice -n 19, CARGO_BUILD_JOBS=2, CARGO_INCREMENTAL=0).
- [x] Fix round 1 (CI toolchain blocker, commit `dc9c9f0`): CI pins
  RUSTUP_TOOLCHAIN=1.91.1 and the Dockerfile builder is rust:1.91.1,
  but aws-smithy-types 1.9.0 (pulled in by `7fdfa71`) declares
  rust-version 1.94.1, so `cargo clippy`/`cargo test` failed before
  compiling. Pinned aws-smithy-types 1.9.0 -> 1.5.0, the highest
  release compatible with rustc 1.91.1 (1.6.1+ all require 1.94.1).
  Every dependent requirement accepts 1.5.0 (aws-smithy-json 0.62.7
  wants ^1.4.9, aws-sdk-s3/aws-sdk-sts want ^1.5.0, aws-config wants
  ^1.4.9). The CVE-2026-18140 fix lives in aws-smithy-json 0.62.7
  itself, which stays at 0.62.7, so the security target is preserved.
  All other crates moved in `7fdfa71` audited via `cargo metadata`
  rust_version: none exceeds 1.91.1. Gates re-run under
  RUSTUP_TOOLCHAIN=1.91.1 (`rustc 1.91.1 (ed61e7d7e 2025-11-07)`)
  with the same guarded lane: `cargo build --locked --workspace` OK
  (3m02s), `cargo test --locked --workspace -j 1` 1530 passed /
  0 failed / 6 ignored, `cargo clippy --locked --workspace
  --all-targets -- -D warnings` OK (52s, 0 errors).
- [x] Demo `demo/package-lock.json`: vite 6.4.2 -> 6.4.6 (CRITICAL
  CVE-2026-140097), postcss 8.5.14 -> 8.5.35, devalue 5.8.1 -> 5.9.4,
  source-map-js 1.2.1 -> 1.3.0, vitest/@vitest/* 4.1.5 -> 4.1.12,
  @sveltejs/kit 2.61.0 -> 2.70.4 (commit `2004973`). Transitive demo
  bumps in the same lock refresh: nanoid 3.3.12 -> 3.3.20,
  chai 6.2.2 -> 6.3.0, tinyrainbow 3.1.0 -> 3.2.1. `demo/package.json`
  vite range floored ^6.4.2 -> ^6.4.6 (patch range only). Gates:
  `npm ci` clean, `npm test` 51/51 passed, `npm run build` OK,
  `npm run check` 0 errors 0 warnings, `NODE_OPTIONS=--max-old-space-size=2048`.
- [x] opentelemetry_sdk 0.31.0 -> 0.32.1: requires a
  Cargo.toml requirement change (0.x semver-breaking), out of the
  lock-only scope. Merged in PR #6 (`5cc0817`; Cargo.toml alignment
  `acf0de7`).
- [x] @sveltejs/kit 3.x (Dependabot #15) and csv-parse 7.x
  (#14): major bumps, out of scope. Remaining `npm audit` after this
  refresh: 1 low (@sveltejs/adapter-node via kit advisories),
  1 moderate (csv-parse), 1 high (@sveltejs/kit 3.x advisories);
  `npm audit --omit=dev`: 1 moderate (csv-parse). All three trace to
  the two deferred major bumps. Merged in PR #15 (`ecb5dcb`) and
  PR #14 (`5bbeac2`).
