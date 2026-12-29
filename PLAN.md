# Surch Global Plan

Updated 2026-12-28. `main` is at
`64565bdfc6fd36d57d2c3d9928a1384f0e18a6ce` (PR #118 merge),
superseding the 2026-12-27 snapshot at `94f18f9` (PR #96 merge)
and the earlier 2026-12-27 snapshot at `9e68cdd` (PR #102 merge)
and the 2026-12-22 snapshot at `2cd74e6` (PR #78, M6; CI runs
`51167844660` and `51167844703` on that SHA remain historical
evidence). Merges since the 2026-12-22 snapshot, by track:
A — PR #88 L71 bounded `_bulk` admission
(`bf52389`), PR #90 L69 seal/densify off the generation handoff
(`a2ac99f`), PR #92 bulk-concurrency docs P2-1 (`20b709e`),
PR #97 date-range, cancellation and per-query memory-limit fixes
(`f6a54cd`), PR #98 request deadline, worker-arena purge and
lock-free filtered reads (`d59fd77`), and PR #100 CI read-lock
measurement test (`8da4914`); B — PR #80 fail-closed bulk
acceptance harness (`65a946d`), PR #81 B1 qualification
fail-closed, Surch side (`3054e40`), and PR #93 proto-final
assembly harness (`727db9d`); C — PR #6 opentelemetry_sdk 0.32.1
(`5cc0817`), PR #15 SvelteKit 3.1.1 (`ecb5dcb`), PR #14 csv-parse
7.0.2 (`5bbeac2`), and PR #84 refresh-interval flaky fix
(`7d77d85`). Conductor journals merged as PR #87 (`18cec6b`),
#89 (`3615f3b`), #91 (`5264da8`), #94 (`ede8280`), #95 (`fc03f7c`),
#99 (`c418d9e`) and #101 (`f532641`). On 2026-12-27, under the
owner GO of that day, three more PRs merged: A — PR #103 F17 P0
plus O3-a composite ranking (`98ac0d5`; fix `384f688`, composite
`7feb241`); D — PR #105 Q748 restart-stability CI job and spec
(`8424d1b`, head `ac10645`); B — PR #96 proto-final consumer
fixes (`94f18f9`, head `ce0e27c`). CI on `94f18f9` is green:
runs `52073824838` (`ci`) and `52073824834` (`docker-build`),
both completed/success. Still open and not counted as merged:
PR #104 draft (`c3543aa`), left as-is on owner instruction and
now largely redundant because its F17 (`98ee2d4`, via #103) and
proto-final (`ce0e27c`, via #96) ingredients merged separately;
PR #107 draft (`29eb680`, O3-b.0 instrumentation and measurement,
CI `52088641562` green, Codex reviews on file), not merged and
closing no counted leaf; and PR #24 (`98de8f0`), open list
checked on 2026-12-27. B0
merged in #57 (`b7c2c8b`). **Production cutover is NO-GO and
production is suspended.** The owner contre-ordre of 2026-12-24
03:50 EST (PR #102, journal `39e3400`, `.track` decision #15
`hold-prod` -> `no-go`) replaces the 03:49 GO: no production
install, release or production step until the indexing gain is
demonstrated, and nothing was launched in production. The owner
GO of 2026-12-27 for PRs #103, #105 and #96 excluded production,
so this freeze is unchanged. Run L
(`6f21b85`, Lot 7) reached 3.12× ES throughput at P1 saturation and
cleared the 2× `_msearch` target at 2.22× matched rows per
CPU-second, up from 1.87× in K. The owner’s read-only
[one-hour production replay](plan/mvp-matchid.md#owner-replay)
will compare the frozen A3 image (`30c85e8`) with `6f21b85`.

On 2026-12-28 16:04 EST the GitHub history was rewritten by an
owner-authorised atomic force-push (roots included); the full backup
was verified (`~/archives/graphify-2812/surch.git`) and the local
clone was converted (`convert-local`, folder work preserved, proven
by snapshot). **All pre-rewrite SHAs cited below are archival only**
— unreachable from the new refs, their objects live only in the
backups; this applies in particular to `2cd74e6`, the `wp/*` SHAs in
the Branch Index and the proof SHAs of PRs #41-#78. Since the
2026-12-27 snapshot, the terms429/postings stack merged sequentially
(PR #109 `a16057c` postings completion, #110 `540dd06` unified term
guard, #111 `f9e2d4e` terms429 lots 0-1, #112 `c5cbceb` lot 2a, #113
`af6a324` lot 3), the graphify→engram renaming phase 1 merged as
PR #116 (`acaaab2`), the P1-2 separate fix as PR #115 (`82a76ac`) and
bench corrections as PR #117 (`8cd3f54`, cited-SHA fixes) and #118
(`64565bd`, `max_concurrent_searches` harness). PR #107 (O3-b.0
instrumentation, `b403f98`) and #108 (`b694b94`) also merged on
2026-12-27; none of #106-#118 closes a counted leaf (see the recount
below). The current qualification image (content-equivalent to the
pre-rewrite `a2e42c5`) is `ghcr.io/rhanka/surch@sha256:2b1c4214…`
(commit `82a76ac19`), delivered to matchID; it supersedes the
historical `be8d657d…` digest cited under Track D. B1 tranches
T1/T2/T3 were delivered and cross-reviewed on both sides on
2026-12-28; the matchID search trial was launched on the evening of
2026-12-28 (owner order).

**Remaining work** is the share of executable leaf tasks still open
across each track in this file and the [finalisation plan](plan/finalisation.md#ordered-lots).
The totals include completed work in collapsed sections. Following
[AGENTS.md](AGENTS.md), divide open leaves by total leaves and round to
the nearest five percentage points. A tilde marks lots that still need
to be broken down.

| Track | PLAN.md leaves | Additional finalisation leaves | Open / total | Remaining | Open lots |
|---|---:|---:|---:|---:|---|
| A | 37 | 4 | 2 / 41 | ~5% | bulk-ingestion acceptance, A4 |
| B | 17 | 2 | 1 / 19 | ~5% | B1 |
| C | 23 | 10 | 2 / 33 | ~5% | C2b, C3b |
| D | 21 | 3 | 1 / 24 | ~5% | D3 |
| E | 38 | 1 | 1 / 39 | ~5% | E1 |

Recounted on 2026-12-28 from the leaf checkboxes in the Track A-E
sections of this file plus [finalisation.md](plan/finalisation.md):
parent checkboxes with indented children are excluded (two each in B
and C), as are D's historical note on the obsolete oracle run and E's
three process and workstation rules. The Conductor Iteration Contract,
Objective F and Maintenance sections are outside tracks A-E and are not
counted. In finalisation.md, A1 is excluded as a duplicate of the
Track A PR #55 checkbox here, the unassigned ES-root checkbox is
excluded, and Track C also counts the five dependency-lock-refresh
leaves in that file, so the Track C summary checkbox here is not
counted separately. Track A counts the bulk-ingestion pointer checkbox
(its detailed leaves live in plan/bulk-ingestion.md, outside this
count): it and A4 are the two open A leaves. The full-scale A3b check
belongs to E1. The previous table (A 1/40, C 4/28) is superseded by
this count; its Track A total did not count the bulk-ingestion
checkbox (36 without it, 37 here). Changes since the 2026-12-22
count: PR #80-#102 close no counted leaf — the harnesses (#80,
#81 Surch side, #93), L71/L69 (#88/#90), the P2-1 docs (#92),
the search fixes (#97/#98) and the CI measurement test (#100)
leave B1 (matchID campaign side and open-load campaigns), A4,
the bulk-acceptance gates, D3 and E1 open. The two deferred
Track C leaves in finalisation.md are now checked there, closed
by the 2026-12-22 evening merges PR #6 (`5cc0817`, with the
Cargo.toml alignment `acf0de7`), PR #15 (`ecb5dcb`) and PR #14
(`5bbeac2`), so the strict checkbox count and the real count
converge at Track C 2/33. Totals are unchanged (A 41, B 19,
C 33, D 24, E 39);
open leaves are A 2, B 1, C 2, D 1, E 1.

**2026-12-28 recount check.** Re-verified by leaf count (PLAN.md
Track A-E sections plus finalisation.md, method above) against
merges PR #103-#118 on rewritten `main` (`64565bd`): none closes a
counted leaf. The terms429/postings stack (#109-#113), PR #115
(P1-2), PR #107 (O3-b.0, merged 2026-12-27) and the bench fixes
(#117/#118) leave the bulk-ingestion gates and A4 (per-route p95
from the production-hour replay, then a whole-mix ABBA gain) open;
A4 still awaits those p95 and the 2026-12-28 evening search trial
may provide them. B1 tranches T1/T2/T3 are delivered and
cross-reviewed on both sides, but the B1 leaf stays open until the
2026-12-28 evening search-trial results are reviewed. D3 stays
open (owner replay, signed acceptance report and cutover decision);
C2b, C3b and E1 are untouched. The count is unchanged — A 2/41
(4.88%), B 1/19 (5.26%), C 2/33 (6.06%), D 1/24 (4.17%), E 1/39
(2.56%), each rounding to ~5% remaining — and this refresh changes
no checkbox.

## Conductor Iteration Contract

This section answers the operational problem observed on 2026-05-20:
single-threaded status loops advanced too little per user turn.

- [ ] At the start of each non-trivial iteration, select a batch with at
  least two independent executable leaves when the worktree allows it.
- [ ] Dispatch up to four parallel agents only when ownership is
  disjoint; keep immediate blocker work local to the conductor.
- [ ] Give every dispatched agent an explicit leaf target expected to
  close at least one checkbox in a branch plan, or to unblock a run that
  closes one.
- [ ] Before final reporting, integrate agent output, run the relevant
  gates, and update the branch plan plus this file if the global state
  changed.
- [ ] If an active thread cannot advance by roughly 10% of its cited
  branch plan in one iteration, report the blocker as a concrete
  missing artefact, run, approval, or dependency instead of returning a
  soft status.

## Branch Index

Integration is on `main`. The long branches provide historical evidence
for [wp/a-optim](plan/wp-a-optim.md) (`30a7b32`; pre-rewrite, archival
only, backup `~/archives/graphify-2812/surch.git`),
[wp/b-test-auto](plan/wp-b-test-auto.md) (`65fc759`; pre-rewrite,
archival only, backup `~/archives/graphify-2812/surch.git`),
[wp/c-ops](plan/wp-c-ops.md) (`2625edd`; pre-rewrite, archival only,
backup `~/archives/graphify-2812/surch.git`) and
[wp/d-matchid](plan/wp-d-matchid.md) (`9e0e6b3`; pre-rewrite, archival
only, backup `~/archives/graphify-2812/surch.git`).
[Infrastructure](plan/main-infra.md) lives on `main`, unchanged by the
2026-12-28 history rewrite.

## MVP matchID - Priority Line (2026-11-15)

The unchanged matchID backend must run on one reproducible release.
The [MVP history](plan/mvp-matchid.md) records indexed search, the
`deces_v2` oracle, persistent reopen, segment snapshots, alias swap and
Lucene scoring on `main`. The available corpus has 28,917,511 documents.

The owner's “2× better than ES” criterion requires ≥2× sustainable
throughput at equal resources (path A) or ≤0.5× the minimum qualifying
ES cost including vCPU and RAM (path B).
CSV independently requires ≥2× matched rows per CPU-second. Every route
must meet ES p95 with zero OOMs, no unexplained discrepancies and stable
SciFact quality. Recovery and owner acceptance remain open.

## Track A - Perf / Optimisation

[CPU lots](plan/cpu-per-request.md) merged through #55. The
[execution plan](plan/exec-lot.md) records A2 cancellation and ES timeouts
(#62, `d328736`), A3 cache and scroll lifecycles (#65, `30c85e8`) and
A3b writes during open scrolls (#66, `1c965ad`). All three merged with
green `es-oracle` checks. Bulk ingestion lots A/B/C/D0 and M0-M6 merged
on 2026-12-22 (PR #71-#78; see the checkbox below). Since then merged:
L71 bounded `_bulk` admission (PR #88, `bf52389`), L69 seal/densify off
the generation handoff (PR #90, `a2ac99f`), the P2-1 design alignment
(PR #92, `20b709e`), the fail-closed bulk acceptance harness (PR #80,
`65a946d`), the date-query fixes (PR #97, `f6a54cd`), the request
deadline, arena purge and lock-free filtered reads (PR #98, `d59fd77`)
and the CI read-lock measurement test (PR #100, `8da4914`; commit
`694cee6`). On 2026-12-27, PR #103 merged (`98ac0d5`): F17 now
reports an unreadable sub-field column above 2,048 matches as an
error (`384f688`, P0) and O3-a ranks only the composite values of
matched documents (`7feb241`). On 2026-12-28 the terms429/postings
stack merged sequentially (PR #109 postings completion `a16057c`,
PR #110 `540dd06`, PR #111 terms429 lots 0-1 `f9e2d4e`, PR #112 lot
2a `c5cbceb`, PR #113 lot 3 `af6a324`), PR #115 merged the P1-2
separate fix (`82a76ac`) and bench corrections PR #117 (`8cd3f54`)
and PR #118 (`64565bd`) landed. None of these merges closes an
acceptance gate: the bulk-ingestion gates and O3-b remain open,
so the bulk-acceptance pointer leaf and A4 stay open, and PR #107
(O3-b.0 instrumentation, `b403f98`, merged 2026-12-27) closes no
leaf. A4 still awaits per-route p95 from the production-hour
replay; the 2026-12-28 evening search trial may provide them.
Production is suspended (Track D). E1 owns open-load qualification.

- [x] PR #41 (`f4451bd`) merged Lots 5c/5d. Term-at-a-time fuzzy scoring
  cut mean CPU 26% on kiri with 920/920 parity. It supersedes #39.
- [x] PR #48 (`1de2930`) added served-path accounting, #49 (`b906f67`)
  added the verified postings visitor and #51 (`89f893a`) added certified
  lexical ranges (Lots 0b, 6a and 4a).
- [x] PR #53 (`631a416`) delivered adaptive fuzzy union (Lot 6b),
  superseding #50. PR #54 (`77f8027`) delivered score demand,
  `track_scores` and sort options (Lot 3).
- [x] A1, PR #55 (`6f21b85`), drives all-required `should` conjunctions
  from the cheapest side. Local kiri ABBA against `77f8027` at 1 CPU
  and 28.9 M documents cut CPU 33% on 292 generated `_msearch` bodies
  and 36% on nested MSM. Median and slow-26 were neutral, frozen Surch
  parity 920/920. Track D records the separate VM run L.
- [ ] Concurrent `_bulk` ingestion plan: [plan/bulk-ingestion.md](plan/bulk-ingestion.md) (design: [docs/design/bulk-concurrency.md](docs/design/bulk-concurrency.md)).
  Lots A/B/C/D0 merged in PR #71 (`7cb2ce0`), #72 (`25bf57c`), #73
  (`fb57fcd`) and #74 (`1e8eb55`). M0-M6 merged on 2026-12-22 in PR #75
  (`f5e3b62`, M0-M2), #76 (`70717d4`, M3-M4), #77 (`02e0a3c`, M5) and #78
  (`2cd74e6`, M6), with green `ci` and `docker-build` on `2cd74e6`
  (runs `51167844660` and `51167844703`). Two owner answers on
  2026-12-22: at 10:40 EST, PR #75 only (conductor handover; PR #75
  merged at 10:41 EST), and at 15:53 EST, PR #76, #77 and #78
  (decision record in `.track/events.jsonl`). The 15:53 answer
  accepted merging with three gates still open, for the VM rerun:
  sequencer p99, 80 000 docs/s sustained (77 718 measured at 29.4 M
  docs over HTTP, 0 lost) and peak RSS vs Lot C / jemalloc. Still
  open, explicitly not met and with no acceptance recorded:
  `_refresh` 2.65 to 3.15 s at 10 M against a 3 s gate, and memory
  of idle indices not shown to be within its gate once idle (M6
  checklist). Production replay on real matchID data also remains
  open (Track D). Post-M6 merges PR #88 (`bf52389`, L71 bounded
  admission), PR #90 (`a2ac99f`, L69 off-lock seal/densify), PR #92
  (`20b709e`, P2-1 docs) and PR #80 (`65a946d`, fail-closed acceptance
  harness) change the harness and the admission path, not these gates:
  the VM rerun still owes sequencer p99, 80 000 docs/s sustained, peak
  RSS vs Lot C / jemalloc, `_refresh` within gate and idle memory.
  Production replay also stays open, with production suspended until
  the indexing gain is demonstrated (PR #102, `39e3400`).

<details>
<summary>Earlier performance evidence</summary>

Surch ingested the **full 171 k TREC-COVID corpus `1.54x` faster than
OpenSearch**
(`56 s` vs `87 s`), reversing the `13.9x` OpenSearch advantage
pre-Lot-1 (`~17.8x` Surch bulk speedup). **Lot 2 skip lists
improved Surch search-latency tail `p95 -13% / p99 -18%`** on the
matchID INSEE workload (isolated in
`2026-05-25-insee-lot2-skiplists-K8s`).

Lot 3 paired K8s perf-proof shows Surch hot path -21/-22/-12/-30 %
p50/p95/p99/max vs pre-FoR `c01b0a2`; runbook + numbers under
`docs/ops/bench-reports/2026-05-20-A-lot3-paired-K8s/`. The durable
axis-by-axis performance state is tracked in
`docs/ops/bench-reports/track-a-performance-ledger.md`. Active
follow-ups live in `plan/wp-a-perf-followups.md`; the cumulative
historical replay line lives in
`plan/perf-replay-wp-a-algo-ledger.md`.

### Earlier CPU and execution work

- [x] PR #34 (`fb05b83`) merged CPU Lot 1 and Lot 0: cost-led conjunction
  and per-phase counters.
- [x] PR #35 (`827b1aa`) merged CPU Lot 2: scoring without whole-term
  decode and with attested document frequency. The owner ordered merge
  ahead of the closure check, which subsequently returned GO.
- [x] PR #36 (`3159c71`) merged E1 and E2: bounded executor, queue
  admission with Elasticsearch-compatible 429, and abandoned queued
  searches dropped. Closure check later returned GO. `47f387d` set the
  `bounded_search` initializer to reconcile PRs #35 and #36.
- [x] PR #38 (`a7c9e56`) merged E8a after three review rounds: bounded
  parallel `_msearch` items, item and envelope 429, count and byte limits
  on waiting envelopes, and a protected single-search slot. Its `took`
  includes queue wait as in Elasticsearch 7, resolving the PR #36
  follow-up. Details are in the [execution plan](plan/exec-lot.md).
- [x] Measure CPU on 26 slow and 62 median matchID query bodies at
  28.9 M docs. Fuzziness plus prefix fell from 1097–1161 ms on main to
  279 ms with Lot 1 and 27 ms with Lots 1 and 2. The median sample mean
  was about 26–33 ms depending on host load. See the
  [CPU evidence](plan/cpu-per-request.md#evidence) for all families.

### Earlier performance work

- [x] Land scalar top-K finalization: `5081cc7`.
- [x] Land lazy `_source` hydration for scored top-K: `3157afb`.
- [x] Land MaxScore/WAND skipping for OR-match top-K: `ed76014`.
- [x] Extend WAND to `multi_match` and drop stale postings builders:
  `65ccfbe`.
- [x] Land Block-Max WAND per-128 max contribution skipping:
  `e38bf91`.
- [x] Land per-index LRU search response cache: `644f62b`.
- [x] Share stored document sources: `4e9405a`, merge `f910094`.
- [x] Replace nested term map with FST term dictionary:
  `c5f3155`, merge `0800f98`.
- [x] Persist per-block stats next to postings:
  `b680232`, merge `6df877d`.
- [x] Add memory metrics and `GET /_surch/stats`:
  `b8ed2bc`, merge `7caf339`.
- [x] Publish historical paired reference baseline in
  `docs/ops/bench-reports/2026-05-16-vs-os-2.17.1/README.md`.
- [x] Add codec block metadata helper:
  `6f56fd2` on `main`, `30a7b32` on `wp/a-optim`.
- [x] Align `surch-index` block metadata sizing with the codec source of
  truth: `2da9249` makes `BLOCK_SIZE` derive from `FOR_BLOCK_SIZE`.
- [x] Finish runtime wiring from encoded FoR postings metadata into the
  search execution path: `df3b0aa`.
- [x] Refresh memory baselines after the FST / shared-source / FoR
  sequence: `2026-05-19-insee-10k-k8s/` (post-FoR) +
  `2026-05-20-A-lot3-paired-K8s/` (paired before/after).
- [x] Follow-up Lot 1 — TREC-COVID bulk scaling closed by
  `367acdc` (incremental `append_to_index`); proof in
  `docs/ops/bench-reports/2026-05-24-ndcg-gate-incremental-bulk-K8s/`,
  Surch TREC-COVID bulk `1001.95 s -> 179.86 s` (`~5.6x` speedup),
  Surch/OpenSearch ratio `13.9x slower -> 2.06x slower`.
- [x] Follow-up Lot 1.5 closed by `8a5150f` / promoted as
  `docs/ops/bench-reports/2026-05-24-ndcg-gate-lot1.5-ram-K8s/`.
  `_refresh` drops the live `PostingsBuilder`; logical free works
  but system RSS recovers only `268 MiB` (`5859 -> 5591 MiB`) due
  to glibc default allocator inertia — addressed by new Lot 1.7.
- [x] Follow-up Lot 1.6 closed by `2e4361e` / promoted as
  `docs/ops/bench-reports/2026-05-24-ndcg-gate-lot1.6-K8s/`.
  Deferred FST term-dictionary build off the bulk path: TREC-COVID
  Surch bulk `139 -> 56 s`, **Surch now `1.54x` faster than
  OpenSearch**; RSS peak `3424 -> 2156 MiB`. NDCG unchanged.
- [x] Follow-up Lot 1.7 closed by `b9f6636` / promoted as
  `docs/ops/bench-reports/2026-05-24-ndcg-gate-lot1.7-jemalloc-K8s/`.
  Switched the Surch global allocator to jemalloc
  (`tikv-jemallocator` 0.6) +
  `MALLOC_CONF=background_thread:true,dirty_decay_ms:0,muzzy_decay_ms:0`.
  Surch RSS peak `5591 -> 3424 MiB` (`-39 %`), Surch RSS final
  `5591 -> 1382 MiB` (`-75 %`), bulk TREC-COVID
  `189 -> 139 s` (`-26 %` allocator bonus).
- [x] Follow-up Lot 2 — Skip lists on the codec FoR path
  (`d73c862`, leapfrog AND). Search-latency gain isolated via a
  paired `insee-bench` (control `b9f6636` vs `d73c862`, same
  jemalloc stack) promoted as
  `docs/ops/bench-reports/2026-05-25-insee-lot2-skiplists-K8s/`:
  Surch tail `p95 -13% / p99 -18%`, p50 flat, NDCG unchanged.
- [x] Follow-up Lot 3 — Next Block-Max WAND step (MaxScore
  block-leapfrog via Lot 2 skip lists). Landed + correctness-proven
  (ranking bit-stable, `ci` green), but **latency-neutral on
  INSEE 10k** (posting lists too short); promoted as
  `docs/ops/bench-reports/2026-05-25-lot3-bmw-skiplist-K8s/`. Kept,
  not claimed as a latency win — benefit regime (large corpora)
  needs a latency harness (Objective F F-gap-4).
- Historical A-replay-1/2/3 promotion is deferred in
  [the replay ledger](plan/perf-replay-wp-a-algo-ledger.md).
- [x] Record a current perf + quality guardrail for the complete hot path:
  `docs/ops/bench-reports/track-a-performance-ledger.md` summarizes
  search latency, bulk, quality, RSS/memory, disk, and SLO axes with
  deltas and missing proof called out explicitly.
- [x] Start the cumulative non-rewrite Track A replay line:
  `perf-replay/wp-a-algo-ledger` commit `2100976` creates
  `plan/perf-replay-wp-a-algo-ledger.md`; K8s run `26193166785`
  promoted the first current-main replay report under
  `docs/ops/bench-reports/2026-05-20-A-replay-current-main-insee-K8s/`.
- [x] Define the required Track A replay proof protocol: K8s is
  mandatory for final replay verdicts, each compared ref needs at least
  three successful repetitions, and promoted reports must preserve image
  tags, pod/cluster configuration, monitoring diagnostics, run ids,
  artifacts, and repeated-run aggregation.
- [x] Preserve failed/invalid replay attempts in the trace: K8s runs
  `26200481514` and `26201223312` are documented as diagnostics only
  and do not count toward the required 3/3 final repetitions.
- [x] Promote the first post-wait-loop-fix current-main repetition:
  `ci-k8s` run `26202012197` on
  `ac558e6d08c7566f8cbc0b96c56a5b943eb1ae79`, artifact
  `7126271947`, report
  `docs/ops/bench-reports/2026-05-21-A-replay-current-main-insee-K8s-rep1/`.
- [x] Close the stable current-main repeated group on
  `61a13f871f810c98379375f2c94a10bbc696ac6e`: K8s runs
  `26202652997`, `26203320060`, and `26204062094` passed with
  artifacts `7126549971`, `7126727126`, and `7126979242`; report
  `docs/ops/bench-reports/2026-05-21-A-replay-current-main-61a13f-insee-K8s/`.

The [P1a](plan/p1a-bool-must-direct.md) and
[P2/P3](plan/p2-segmented-postings.md) plans retain the external
measurement requirements for historical claims.

</details>

## Track B - Test Automation / Perf Reporting

B0 reconciles the branch plans and the release queue. B1 T1/T2/T3 delivered
and cross-reviewed 2026-12-28 (fail-closed reporting + instrumented
envelope windows + concurrency param wiring, both repos) ; leaf closes
on the 2026-12-28 evening search-trial results. The benchmark lane owns
the reproducible report and explicit SLO verdict.
The local 28.9 M document bench volume was deleted on 2026-12-18 at
the disk threshold. Parity gates now rely on `es-oracle` and the matchID VM.
Since the 2026-12-22 snapshot, the Surch-side B1 fail-closed changes
merged in PR #81 (`3054e40`), the bulk acceptance harness merged in
PR #80 (`65a946d`) and the proto-final assembly tool merged in PR #93
(`727db9d`). On 2026-12-27, its proto-final consumer fixup PR #96
merged (`94f18f9`, head `ce0e27c`): same-requires multiset page
comparison, an unclosed chronology making the whole run INVALID, and
search memory counted from engine start to stop. B1 stays open until
the 2026-12-28 evening search-trial results are reviewed: tranches
T1/T2/T3 are delivered and cross-reviewed on both sides, but the
open-load campaigns and the SLO remain undemonstrated until that
trial.

- [x] PR #52 (`b326c37`) dropped the flaky wall-clock assertion in the
  reopened disk scoring test and corrected PR #41 status.
- [x] Historical paired RSS replay and Lot 4 are complete. Evidence is in
  `docs/ops/bench-reports/2026-05-23-ndcg-gate-7Gi-RSS-K8s/`.

<details>
<summary>Earlier benchmark and reporting evidence</summary>

- [x] Bench plumbing exists:
  `scripts/bench/run-pair.sh`, `scripts/bench/rss-sample.sh`,
  `make bench-*`, `make report`, `artillery_bench`, `bench_report`.
- [x] Promoted historical SciFact paired baseline exists:
  Surch `NDCG@10 0.6576`, reference `0.6537`;
  Surch `Recall@10 0.8100`, reference `0.8033`.
- [x] Promoted BAN Paris 25k baseline exists:
  Surch `p50 0 ms`, `p95 20 ms`, `max 20 ms` vs reference
  `20 / 108 / 108 ms`.
- [x] `ec31e69` emits `summary.md` plus stable `summary.json`
  (`surch.bench.summary.v1`); `6a1fe89` fixes rustfmt.
- [x] `bd00e9e` adds promoted human output via `--promote-dir`:
  `summary.md` stays local, promoted reports write `README.md`, and
  `summary.json` remains the agent/CI machine contract.
- [x] BAN HTTP Surch/Elasticsearch reports now emit
  `surch.bench.ban_http.v1` and are rendered by `bench_report` into
  human Markdown plus `summary.json`.
- [x] BAN HTTP CLI now presents the paired path as Surch/Elasticsearch:
  `--elasticsearch-url` is the documented flag and `--opensearch-url`
  remains only a legacy alias.
- [x] BEIR `ndcg-gate` now emits a promoted diagnostic report:
  `docs/ops/bench-reports/2026-05-20-ndcg-gate-K8s/`
  from GHA run `26157480132`.
- [x] Add paired RSS reporting for Surch vs Elasticsearch.
  - [x] Wire RSS peak/final into the K8s Track A replay artifact family
    before any A-replay memory-layout report claims a memory win.
- [x] Diagnose the TREC-COVID quality blocker before making it an
  acceptance gate.
  - [x] `61a13f8` makes the TREC-COVID script fail closed on HTTP
    errors and keeps bulk chunks below Surch's 16 MiB request cap; old
    run `26157480132` was a false green with hidden 413/400 curl
    failures.
  - [x] Rerun `26202629281` on `61a13f8` failed closed as intended:
    no 413 remained, but a remaining HTTP 400 stopped the gate before a
    summary could be published.
  - [x] Instrumented `ndcg-gate` run `26203362568` isolated
    `missing source line after \`index\` action` on chunk `bulk.0000`
    (split-by-byte cut between an `index` action and its source);
    `ff0d31c` rewrites the bulk chunker in awk on pair boundaries and
    `26266507485` confirms the HTTP 400 chain is fixed.
  - [x] Memory ceiling walked from 512 MiB to 4 GiB (OOM moved
    chunk 3 -> 16 -> 19 of ~21) then resolved by the node pool
    upgrade + Surch `7Gi` container cap in `d9cac15`: `ndcg-gate`
    run `26304471549` ingests the full 171 k corpus end-to-end in
    ~30 min (`conclusion=success`, artifact `7167929039`).
  - [x] Promoted `docs/ops/bench-reports/2026-05-22-ndcg-gate-7Gi-K8s/`
    with the full SciFact + TREC-COVID cross-engine numbers and
    cross-linked the Track A performance ledger Bulk + Quality rows.
    TREC-COVID is now a real cross-engine baseline (Surch NDCG@10
    `0.4750` vs OpenSearch `0.4902`, Surch trails by `-3.1%`),
    SciFact stays the active acceptance gate.
- [x] Quota-unblocked `ndcg-gate` was dispatched and promoted
  (`poc-k8s` live quota `1500m/1Gi`, `4500m/6Gi`; run
  `26157480132`).

</details>

## Track C - Ops / Packaging / Snapshots

C1 merged in PR #56 (`61255bb`). Segment merges now abort on input read
or decode failures and preserve the previous generation (P0 integrity).
Muse approved the fixes after an initial NO-GO. CI passed and all 920
cases matched pre-merge `main` on the 28.9 M document benchmark volume.
See the [C1 review and tests](plan/finalisation.md#baseline-evidence-and-merge-status).
C2 merged in #60 (`dec0ee3`) with verified packaging and persistent
Helm deployment. PR #63 (`8b1bacd`) limited image builds to native
`linux/amd64`.
The owner must replace the `surch.pub` placeholder and configure the CI
signing secret before the first signed release. C3 recovery code merged
in #61 (`32d9ebe`). The matchID VM drill still needs full-scale S3 size,
restore to first query, restart, 30×500 ingest vs ES and rollback within
five minutes on the frozen release. History rewritten 2026-12-28
(atomic force-push, verified backup `~/archives/graphify-2812/surch.git`,
local clone converted); current qualification image
`ghcr.io/rhanka/surch@sha256:2b1c4214…` (commit `82a76ac19`) on
rewritten `main`, superseding the historical `be8d657d…` digest.
C2b (owner signing key/secret) and C3b (full-scale machine drill)
are unchanged.

- [x] [ES7 writes](plan/es7-write-compat.md) merged as #43 (`cbbee40`)
  and #44 (`5e240ce`), including conditional writes and persisted
  `_version` and `_seq_no` in META 5 with formats 2–4 readable.
- [x] [Base images](plan/base-images.md) include #42 and #45, runtime
  digest `f09262d6` in #46 (`23ee7f7`) and curl probes in #47 (`9c770e5`).
  C2 pinned the remaining base images. Lot 3b merged in PR #68
  (`272c699`, branch `base-images-lot3b`, merged 2026-12-19):
  bench-driver on the pinned `base/toolbox-bash:1@sha256:2ace8196…`
  with `/usr/local/bin` on `PATH`; kiri smoke green, provenance gate
  verified (cosign v3.0.2, 2026-12-19), CI smoke blocker (run
  `50571633413`, exit 127) fixed, conductor `workflow_dispatch` re-run
  of `docker-build.yml` passed on `dde22e1`: run `50576311383`, jobs
  build=success, smoke=success (`b1_oracle --help` + curl/jq probe by
  digest inside the real `bench-sha` image), candidate=skipped.
- [x] Persistence (`8504241`), snapshot v2 with restore rename (`a65add8`)
  and release verification (`75a7b35`) shipped on `main`.
- [x] Dependency lock refresh 2026-12 merged in PR #69 (`f276d13`,
  branch `deps-lock-refresh`, base `272c699`, merged 2026-12-20):
  grouped Dependabot patch/minor
  resolution. Rust `Cargo.lock` (`7fdfa71`): aws-smithy-json 0.62.7,
  quinn-proto 0.11.19, rustls 0.23.46, cmov 0.5.4, serde_with 3.21.0,
  tar 0.4.46. Fix round 1 (`dc9c9f0`): aws-smithy-types pinned
  1.9.0 -> 1.5.0 because 1.9.0 requires rustc 1.94.1 while CI pins
  RUSTUP_TOOLCHAIN=1.91.1; 1.5.0 is the highest 1.91.1-compatible
  release and the CVE-2026-18140 fix stays in aws-smithy-json 0.62.7.
  Demo lock (`2004973`): vite 6.4.6 (CRITICAL CVE-2026-140097),
  postcss 8.5.35, devalue 5.9.4, source-map-js 1.3.0, vitest 4.1.12,
  @sveltejs/kit 2.70.4 — npm ci/test/build/check all green. The three
  deferred bumps then merged on 2026-12-22 evening: opentelemetry_sdk
  0.32.1 in PR #6 (`5cc0817`; Cargo.toml alignment `acf0de7`),
  @sveltejs/kit 3.1.1 in PR #15 (`ecb5dcb`) and csv-parse 7.0.2 in
  PR #14 (`5bbeac2`), closing the two deferred leaves counted in
  finalisation.md. Evidence:
  [finalisation plan](plan/finalisation.md#dependency-lock-refresh-2026-12).

<details>
<summary>Earlier packaging and snapshot evidence</summary>

- [x] PR #42 (`54cfa38`) puts the `runtime` image on the owner's hardened
  base `ghcr.io/rhanka/base/cc:glibc`, pinned by digest from
  `rollout.json` `current.cc.digest` and running as `USER 65532`; `dev` and
  `bench-dev` publish on `main` pushes, `latest` and semver on `v*` tags,
  and `sha-*` tags are unchanged. Image 13 MiB against 17 MiB for the
  distroless base; smoke A/B over 5 000 documents and 200 fuzzy searches
  kept hits, ids and scores identical with equivalent time and RSS. The
  rule lives in `docs/ops/base-images.md`. DeepSeek review GO.
- [x] PR #45 (`df87a22`) makes the four bench scripts busybox-safe
  (`$EPOCHREALTIME`, `/proc` `VmRSS`, `LC_ALL=C`, NDCG awk reduction
  without libm, constants at `1e-15`), which prepares the bench-driver
  move to `base/toolbox-bash`. DeepSeek review GO.
- [x] PR #43 (`cbbee40`) gives document writes Elasticsearch 7
  auto-generated ids: `_bulk` index/create and `POST /{index}/_doc`
  without `_id` receive a 20-character time-based URL-safe base64 id,
  while update and delete without an id fail with
  `action_request_validation_exception`. DeepSeek review GO, and no impact
  on matchID `deces` indexing, which sets `_id` to the UID.
- [x] Docker, Helm, release, signing, and SBOM work landed.
- [x] Snapshot and SLM work started on `wp/c-ops`.
- [x] SLM policy API merged on `main`.
- [x] `0a4ca02` refreshes snapshot/packaging plans against repo state.
- [x] `b14ca94` replaces stale `_pending_` workpackage rows with
  shipped SHAs.
- [x] `92a8ed9` covers and implements SLM `retention.max_count`
  pruning for successful snapshots.
- [x] SLM `retention.expire_after` now prunes expired successful
  snapshots while `min_count` preserves the newest snapshots.
- [x] S3/MinIO snapshot/restore e2e coverage landed on `main`:
  `b929dff` swaps the mock for MinIO and `d409cf3` bounds container
  startup.
- [x] The MinIO e2e test now requires `SURCH_MINIO_E2E=1` plus Docker;
  default `cargo test --workspace` skips the testcontainer path after
  GitHub run `26193965044` showed runner-side MinIO startup could hang.
- [x] Finish snapshot REST coverage.
  - [x] `GET /_snapshot/{repo}/_all` lists every snapshot in the
    repository using the same `snapshots: [...]` envelope as
    unitary snapshot GETs.
  - [x] `POST|GET /_snapshot/{repo}/_verify` round-trips a probe
    blob and returns the ES `{"nodes":{"local":{"name":"surch"}}}`
    envelope.
  - [x] `GET /_snapshot/_status` and `GET /_snapshot/{repo}/_status`
    return the ES `{"snapshots": []}` empty envelope (synchronous
    take model, no in-flight snapshots).
  - [x] `GET /_snapshot/{repo}/{snap}/_status` and
    `GET /_snapshot/{repo}/_all/_status` emit the ES per-snapshot
    `state` + `shards_stats` + per-index `indices` envelope.
- [x] Finish restore coverage.
  - [x] `POST /_snapshot/{repo}/{snap}/_restore` refuses to restore over
    an existing live index with `400 snapshot_exception` and an explicit
    `already exists` reason.
- [x] Finish remaining SLM retention behavior beyond `max_count`.
- [x] Release verification reproducible from CI artefacts: `75a7b35`
  ships `scripts/verify-release.sh` (tag-driven, fail-closed) and
  `docs/ops/release-verification.md` covering sha256 + minisign +
  cosign + SBOM CycloneDX + image GHCR runtime/bench.
- [x] Preserve a minimal path to inspect failing snapshot runs.

</details>

## Track D - matchID

The [`span_first` adaptation](plan/span-first-2812.md) is in progress on
`fix/span-first-2812`. Lots 1–3 passed local span, score, mapping and
persistence tests and the SciFact quality comparison. Lot 4 matched
5 760/5 760 requests against the general Surch path. The 30 Elasticsearch
oracle cases passed in run `52521355097`. The frozen replay, release
latency comparison of `main` against the full PR with ordinary queries,
and integration are pending.

[MVP qualification](plan/mvp-matchid.md#december-performance-qualification)
uses ES 8.6.1 for backend behaviour. D1 (#58, `090cabd`) checks every
`_msearch` item and blocks both mapping legs on divergence. D2 (#59,
`b186880`) closed the document, sort and fuzzy filter gaps with 920/920
frozen Surch parity. D3 still requires unchanged-backend acceptance.
Production is suspended: the owner contre-ordre of 2026-12-24 03:50 EST
(PR #102, journal `39e3400`, `.track` decision #15 `hold-prod` -> `no-go`)
replaces the 03:49 GO — no surch production install or release step until
the indexing gain is demonstrated, and nothing was launched in production.
On 2026-12-27, PR #105 merged (`8424d1b`, head `ac10645`): the Q748
restart-stability job, its negative proof (`ac10645`) and the spec in
`spec/Q748_SCORE_STABILITY.md` are now in CI on `main`. D3
unchanged-backend acceptance is unchanged and remains open.
matchID received the [frozen digest](plan/mvp-matchid.md#owner-replay),
now superseded by the current qualification image
`ghcr.io/rhanka/surch@sha256:2b1c4214…` (commit `82a76ac19`, includes
A3b) delivered to matchID. The replay awaits matchID PR #155 and the
production capture; the 2026-12-28 evening search trial is underway.
Rented dataprep (2026-12-27/28): 57,709.8 docs/s against the ES
reference 42,500 docs/s, expected documents exact; the formal FAIL
is the designed deduplication delta (159,812 documents), and
destruction is proven (2026-12-28 13:47:19Z, 46 min, 0.92 EUR HT).
D3 unchanged-backend acceptance remains open.
The [older Phase 4 queue](plan/wp-d-matchid-phase4.md) is historical.

**Monthly run, 2026-12-22.** Two paid attempts failed before Surch ever
started (~6 EUR lost in total — about 5.40 EUR for the first attempt
and 0.60 EUR for the second, per the conductor handover
`~/src/ubuntu/janitor/log/handover-2212/surch.md`; matchID-side
causes: the data-access file `s3.env` was not delivered to the
recreated VMs, then the slot filter `surch-w30` matched no image in
the manifest for role j). Surch was not at fault. Standing
requirement: no third paid attempt before a complete, free, reviewed
rehearsal (30 writers on a small extract, image
`sha-2cd74e6cbb60058429d4e1864cbcdf465346b7bc`). As of 16:14 EST the
rehearsal is frozen pending an explicit swarm green light; the
matchID fix commit `5a75e3eb` was cross-reviewed at 16:02 EST
(approved with reserves, `REVIEW-FIX-SHUTDOWN-RAPPORT.md`).
Container test step 1 is not green overall: the priority suites pass
(`bootstrap.test.sh` exit 0, 85 `ok`; the negative proof is
obtained), but seven suites are red (run-a, run-c, run-d, run-e,
run-g, run-i, run-j). They were later attributed to test and
environment assumptions (container jq 1.6, missing mapping bundles,
cache under `/tmp`, mawk; the exact causes for run-a, run-g and
run-c case 14 stay unqualified for lack of logs) and not to
`5a75e3eb` (`QUALIF-RAPPORT.md` in the matchID lane). The rehearsal
is postponed to 2026-12-23 after 11:00 EST.

- [x] ES oracle runs `47535237651` (backend 17/17, dynamic mapping
  16/16) and `47930390204` (errors 37/37) passed those suites.
- [x] J (`89f893a`) reached 3.04× P1 throughput, warm Surch/ES CPU
  0.38 / 0.20 at P1 / P2 and 1.89× `_msearch` efficiency.
- [x] K (`77f8027`) reached 2.92× P1 throughput, warm CPU 0.39 / 0.21
  and 1.87× `_msearch` efficiency. Six batches used 14.67 s vs ES
  27.50 s CPU. K needed about 6.3% less Surch CPU to reach 2×.
  Ingest was 14,183 vs ES 13,442 docs/s with a 4.83 GB peak.
  J and K both passed 292/292 with verified ties treated as equivalent.
- [x] L (`6f21b85`) reached 21.0 vs ES 9.5 matched rows per CPU-second
  on `_msearch` (2.22×, pass) using 12.51 vs 27.75 s CPU. P1 saturation
  was 122.9 vs 39.4 req/s (3.12×), warm Surch/ES CPU 0.34 / 0.17 at
  P1 / P2. Tie-equivalent parity was 292/292, with zero OOMs and
  Surch ingest of 14,198 docs/s.

<details>
<summary>Earlier VM and parity evidence</summary>

- [x] PR #33 (`692a7b4`) merged on GPT review GO. The whole-index
  constant-score shortcut serves the empty `function_score` shape with
  `min_score: 0`, aggregations and hits. At 28.9 M docs, the OOM at 44 s
  became HTTP 200 in 108 ms. Frozen Surch reference parity was 920/920.
- [x] PR #40 (`e90f0b9`) merged on GPT review GO. Bounded fuzzy source
  verification fixed a case with Elasticsearch 0 hits and Surch 1.
  Each direct `should` counts once toward `minimum_should_match`.
  The 920-case frozen Surch reference stayed unchanged, and median CPU
  was down 4%, within noise. Elasticsearch parity is a separate gate.
- [x] PR #43 (`cbbee40`) auto-generated document ids have no matchID
  impact: `deces` indexing sets `_id` to the UID.
- [x] Run G, cold VM pass: traffic-weighted Surch/Elasticsearch CPU was
  0.60 at 2.5 CPU / 8 GiB and 0.54 at 2 CPU / 4 GiB. Surch had zero OOMs
  at 2 CPU / 2 GiB. The warm passes are invalid because the harness left
  the response cache enabled.
- [x] Run H (`f4451bd`, before the CPU lot sequence): Surch/Elasticsearch
  CPU was 0.44 warm and 0.52 cold at P1, and 0.19 warm and 0.40 cold at
  P2. Closed-loop P1 throughput was 40 req/s for Elasticsearch against 95
  for Surch (`x2.38`), warm p95 `/search` at P1 fell from 109 to 76 ms,
  and `_msearch` matched rows per CPU-second were 9.5 for Elasticsearch
  against 12.9 for Surch, so `x1.36` leaves the `x2` target unmet.
- [x] Run I (`5e240ce`): full reindex ran at 15 325 documents/s against
  13 239 for Elasticsearch with zero OOMs, `total_diff` 0 and zero score
  differences. Tie-equivalent parity was 291/292; the single miss is
  index 9, the first tie group cut by `from`, so it is probable but
  unverified. Strict parity stays indicative only, and the decision is
  that tie-equivalent parity is the reference parity.
- [x] A10 sub-field fan-out kept B1 parity (30/30, run `26404122287`).

- [x] Intake flow exists under `docs/wp-d-matchid/incoming/`,
  `decisions/`, and `gap-analysis.md`.
- [x] Replay fixtures exist under `tests/matchid_compat/`.
- [x] `3cdac1f` implements `bool.must_not`.
- [x] `e532a08` syncs gap-analysis with A3 and B1 replay state.
- [x] B1 replay executes all 30 requests against Surch HEAD.
- [x] `e8aca54` documents the `deces_v1` Elasticsearch oracle
  gate and human `summary.md` output.
- [x] The `deces_v1` Elasticsearch oracle gate is now an executable
  script with a local `--dry-run`, so the external run no longer depends
  on copying Python out of Markdown.
- [x] Execute the Elasticsearch 8.6.1 oracle gate and refresh fixture
  expectations from that reference, not Surch:
  `ci-k8s` run `26192816780` PASS, 30 requests, 0 skipped,
  0 divergence; promoted report
  `docs/ops/bench-reports/2026-05-20-b1-oracle-ES861-K8s/`.
- [x] Keep `docs/wp-d-matchid/gap-analysis.md` in sync with the
  Elasticsearch 8.6.1 oracle replay and document remaining parity gaps.
- [x] Clean the active matchID docs so B1 and the swap guide point at
  Elasticsearch 8.6.1 as the live oracle; OpenSearch 2.17 remains only
  historical/client-compat context.
- [x] Historical note: `ci-k8s` run `26136585015` targeted the obsolete
  pre-correction oracle image; it is no longer the active matchID target
  and must not be used as final D parity proof.

</details>

## Track E - Infra K8s / poc-k8s

`ci-k8s` / poc-k8s retired on 2026-11-16. The GitHub runner hosts `es-oracle`,
and the matchID session carries heavy benchmarks on the VM bench.
Kapsule serves matchID production. The [infra plan](plan/main-infra.md)
records the VM diagnostics and preserves historical Kubernetes evidence.

E1 covers executor E10 on temporary matchID VMs. The
[qualification protocol](plan/finalisation.md#gates-and-proofs) includes
paired open load, overload, disconnect, cold-start and teardown evidence.
It also covers RSS and scroll admission on full-scale `deces` with A3b.
Local RSS rose from 64.7 to 70.4 MiB with 500 open scrolls.
The design audit recorded green CI `49915677490` and image build
`49915677907` at the earlier baseline and PR #55 CI `49962307511` at
`e90f0ef`. These runs do not establish oracle coverage at `6f21b85`. PR #100
(`8da4914`, commit `694cee6`) adds a CI test measuring write latency
during a long filtered scan; it is test evidence for the read-lock
question, not a VM qualification run, so E1 stays open. Production is
suspended until the indexing gain is demonstrated (PR #102, `39e3400`).

### Process and workstation rules

- [x] Owner rule (2026-12-10): Codex is reserved to tkm. Surch build lanes
  use DeepSeek flash, or Muse Ember outside freezes; reviews go through
  the ChatGPT web queue or a read-only DeepSeek pass as the merge gate.
- [x] Owner rule (2026-12-16): a code review is done by another model
  family than the one that built the lot. When the merge-gate reviewer
  shares the builder's family, another family reviews instead.
- [x] Host incident (2026-12-13 around 22:2x): dm-crypt without TRIM
  saturated the disk. Fleet rule since then: one heavy kiri job at a time
  under `~/.kiri/fleet.lock`, with `timeout --foreground` and stdin from
  `/dev/null`; cargo lanes run under a 400 % CPU quota with
  `RUST_TEST_THREADS=4`.

<details>
<summary>Historical Kubernetes evidence</summary>

- [x] Former infra surface included `.github/workflows/ci-k8s.yml`,
  `deploy/k8s/jobs/` and `docs/ops/k8s-ci.md`.
- [x] Recent `main` fixes hardened burst-bench failure handling and PVC
  bootstrap.
- [x] `23e60b8` makes `ci-k8s` fail fast when the expected GHCR image
  is missing.
- [x] `ci-k8s` run `26038117579` failed in 16s instead of the prior
  30m timeout pattern; `ci` run `26038398172` was green.
- [x] `5c25463` aligns image handoff on `sha-<full commit SHA>` across
  `docker-build.yml`, `release.yml`, `ci-k8s.yml`, and `make bench-k8s`;
  missing-image errors now print the exact remediation command.
- [x] Docker builder toolchain aligned with the Cargo.lock MSRV floor
  (`rustc >= 1.91.1`) after `docker-build` run `26057290880` exposed
  the stale `rust:1.88` base image.
- [x] K8s Job manifests now consume the same `sha-<full commit SHA>`
  image tag that `docker-build.yml`, `ci-k8s.yml`, and `make bench-k8s`
  verify before dispatch.
- [x] `ci-k8s` run `26058595173` proved the image tag reaches K8s and
  uploaded
  `k8s-bench-ndcg-gate-236980c600a60c40a8f28e2c433558c59ec5d5f7`.
- [x] `ci-k8s` wait logic now fails early on pod phase `Failed`,
  terminal container waiting / terminated reasons, and non-zero
  container exits.
- [x] Runtime blockers from `26058595173` are diagnosed: the distroless
  Surch runtime image cannot run `/bin/sh` as a benchmark driver, and
  the reference engine sidecar needs a compatible per-container security
  context.
- [x] Docker build now publishes a separate shell-capable benchmark
  driver tag `bench-sha-<full commit SHA>` next to the distroless
  runtime tag.
- [x] `docker-build` run `26063701483` proved the runtime image still
  publishes, then failed the new bench-driver stage because
  `.dockerignore` excluded `scripts/bench/scifact-ndcg.sh`.
- [x] `.dockerignore` now re-includes only
  `scripts/bench/scifact-ndcg.sh` from the ignored scripts tree, so the
  bench-driver stage can copy the K8s SciFact gate script.
- [x] `docker-build` run `26064128510` published both runtime and
  bench-driver images for `6a493e0`.
- [x] `ci` cargo-test job is now fail-closed with `timeout-minutes: 20`
  after run `26193965044` exposed an open-ended testcontainer hang.
- [x] `ci-k8s` run `26064198159` proved the published GHCR runtime and
  bench-driver images are pullable by K8s, and `ndcg-driver` reached
  benchmark execution then exited `0` after reaching the report-write
  path.
- [x] The next K8s blocker is diagnosed: regular engine sidecars kept
  the Pod running after the driver completed, so the Job timed out at
  30 min despite benchmark execution.
- [x] `scifact-ndcg.sh` now uses a writable temporary bulk NDJSON when
  the BEIR corpus mount is read-only and fails closed on shell, `jq`, or
  `curl` errors.
- [x] `ndcg-gate` and `insee-bench` use the bench driver tag for
  scripts/tools while keeping `surch-api` on the runtime image.
- [x] `ndcg-gate` and `insee-bench` now declare Surch and the reference
  engine as restartable init-container sidecars, so the Job can complete
  when the benchmark driver exits.
- [x] The reference engine sidecar declares its own `1000:1000`
  security context instead of inheriting the Surch runtime user.
- [x] `make bench-k8s` prints both the runtime and bench driver image
  tags before dispatch.
- [x] `f6687db` added a shell/tar-capable bench driver path plus an
  `ndcg-gate` summary output; `docker-build` run `26066037314` and
  `ci-k8s` run `26066084990` proved the images and Job completion path,
  then exposed that post-completion `kubectl cp` cannot be the only
  report collection path.
- [x] `09d1f15` reconstructs benchmark summaries from marked driver
  logs for both `ndcg-gate` and `insee-bench` when direct `/reports`
  copy is unavailable after container termination.
- [x] `docker-build` run `26066406292` published both runtime and
  bench-driver images for `09d1f15`.
- [x] `ci-k8s` run `26066458910` completed `ndcg-gate` with
  `SuccessCriteriaMet=True`, `Complete=True`, and artifact
  `k8s-bench-ndcg-gate-09d1f15dedb3e176ae6a9d5f89ef49100496776f`
  containing `ndcg-gate.summary.md` and `ndcg-gate.bench.json`.
- [x] `ci-k8s` now samples `kubectl top` during the wait loop after run
  `26200481514` showed post-completion pod metrics can be unavailable;
  that run is a K8s smoke, not a final A-replay repetition.
- [x] `ci-k8s` run `26201223312` diagnosed the next wait-loop edge:
  `insee-bench` produced a benchmark summary, live pod samples, and
  final `SuccessCriteriaMet=True` / `Complete=True`, but the workflow
  false-failed on expected restartable init-container sidecar exits
  after the benchmark driver exited `0`.
- [x] When a Job pod reaches `phase=Succeeded`, `ci-k8s` now waits for
  `condition=complete` before evaluating terminal sidecar exits, keeping
  the early failure checks without masking a successful Job.
- [x] Re-run `insee-bench` after the sidecar-completion wait-loop fix:
  runs `26202012197`, `26202652997`, `26203320060`, and `26204062094`
  uploaded benchmark summaries, Job conditions, pod diagnostics, and
  live pod metrics samples; `26202012197` is a single-repeat
  diagnostic, and the final repeated Track A group is the stable
  `61a13f8` triplet.
- [x] `ci-k8s` served as the standard heavy-run target: the paired
  `ndcg-gate` run promoted as
  `docs/ops/bench-reports/2026-05-23-ndcg-gate-7Gi-RSS-K8s/`
  produces summary, bench JSON, paired RSS envelopes
  (`surch.bench.rss.v1`), Job conditions, pod describe, live metrics
  samples, and cluster events in a single artifact reconstructed
  from driver-log markers after Job completion.
- [x] Apply the Surch tenant quota bump from `poc-k8s` HEAD `980d58d`
  to the live cluster: quota now reads `requests.cpu=1500m`,
  `requests.memory=1Gi`, `limits.cpu=4500m`, `limits.memory=6Gi`.
- [x] Always publish run diagnostics and artefacts on failure.
- [x] Provide a shell-capable benchmark driver image/stage for
  `ndcg-gate` and `insee-bench`.
- [x] Move the reference engine sidecar to a compatible per-container
  security context.
- [x] Verify on GitHub Actions that a published GHCR image reaches
  `ndcg-gate` benchmark execution after the runtime fixes.
- [x] Verify on GitHub Actions that the restartable sidecar manifests
  report Job `Complete=True`.
- [x] Turn `make bench-k8s` into a real entry point.

</details>

## Objective F - Scientific perf write-up

Paper work is deferred outside release qualification. The
[paper plan](plan/wp-f-perf-paper.md) retains the historical scope.

- [x] Feasibility assessed and current Track A/F5 readout finalized as
  an engineering performance report. Recent lots are cleanly
  K8s-isolated, the available workloads have multi-rep confirmation
  where final claims are made, and caveats are explicit.
- [x] F1 — methodology section shipped: `docs/paper/methodology.md`
  (system under test, environment, workloads, metric schemas,
  SLO/quality guardrails, fairness controls, isolation protocol,
  the single-run limitation, reproducibility).
- [x] F2 — 3-rep re-runs DONE for the available workloads:
  ndcg-gate bulk+RSS+quality (`2026-05-25-F2-ndcg-3rep-K8s/`: Surch
  TREC-COVID bulk median `70.96 s` non-overlapping vs OS `109.73 s`;
  RSS `2168 MiB ±0.5%`; NDCG bit-stable) and insee-bench latency
  (`2026-05-25-F2-insee-3rep-K8s/`: Surch median
  `1.5/4.1/8.4/40.6 ms` vs OS `4.0/12.2/26.3/223.1 ms`, `2.7–3.1x`
  faster).
- [ ] F3 — Complete isolation for any further individual claims.
  Historical optimisation isolation switched from old-SHA replay
  to forward toggles on `perf-isolation` for WAND/MaxScore,
  LRU cache, top-K/lazy hydration measured; remaining historical family
  only matters if the final paper claims those optimisations one-by-one.
- [x] F4 — additional workloads delivered for the first draft:
  TREC-COVID large-corpus latency harness, 3-rep latency report, hits
  equivalence probe, and BEIR NFCorpus/FiQA quality widening.
- [x] F5 — Track A article/reporting readout assembled in
  `docs/paper/draft.md` with four-axis scorecard, optimisation
  trajectory, rendered SVG figures under `docs/paper/figures/`, caveats,
  and final A+F5 performance summary.
- [ ] F6 — Assess full-scale VM results for publication with comparable
  caps, exact counts, throughput, duration, RSS and failure modes. Run K
  supersedes the June 1.36 M preflight as the operational ingest record.

## Maintenance outside tracks

- [x] Dependabot demo deps: resolved in the grouped lock refresh merged
  in PR #69 (`f276d13`; `2004973`, demo lock; `7fdfa71` + `dc9c9f0`,
  Rust lock).
  The deferred major bumps and the opentelemetry_sdk 0.32.1 move then
  merged on 2026-12-22 evening: PR #15 (`ecb5dcb`), PR #14 (`5bbeac2`)
  and PR #6 (`5cc0817`, Cargo.toml alignment `acf0de7`). See
  [plan/finalisation.md](plan/finalisation.md#dependency-lock-refresh-2026-12).
- [x] Legacy `plan/00_AUTONOMOUS_PORTAGE_EXECUTION.md` (dated
  2026-05-04, predates the A-E track split) archived under
  `archive/plan/`.
