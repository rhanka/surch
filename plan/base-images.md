# Base Images Plan

- Primary track: C - ops / packaging / snapshots.
- Branch: `base-images-lot3b` for Lot 3b; the runtime repin (#46) and
  probe update (#47) are already merged on `main`.
- Ownership: ops/packaging owns the `Dockerfile` stages and the GHCR tag
  contract. The base images themselves are owned by the base-images
  pipeline (`rhanka/base-images`): Surch pins, verifies and follows, it
  never builds a base.

## Finality

Ship every Surch image on the owner's hardened, signed base images, pinned
by digest, so the runtime and the bench driver share one supply-chain
contract and no stage pulls a floating tag.

## Scope

The `builder`, `runtime` and `bench-driver` stages of `Dockerfile`, the
digest pinning rule, the tags `docker-build.yml` publishes, and the bench
scripts as far as they constrain the bench-driver base.

## Out of scope

Release signing, SBOM and `scripts/verify-release.sh` verification are in
[wp-c-ops.md](wp-c-ops.md). Elasticsearch 7 write-surface compatibility is
in [es7-write-compat.md](es7-write-compat.md). Kubernetes benchmark
plumbing is historical and lives in [main-infra.md](main-infra.md).

## Lots

- [x] Lot 1 - Runtime on the hardened base, PR #42 (`54cfa38`).
  - [x] Move the `runtime` stage from `gcr.io/distroless/cc-debian12:nonroot`
    to the owner's hardened base `ghcr.io/rhanka/base/cc:glibc`, pinned by
    the digest published as `current.cc.digest` in `rollout.json`.
  - [x] Keep the numeric `USER 65532` so the image never depends on a
    `nonroot` name resolving.
  - [x] Document the base per stage, the digest pinning rule, the bump
    procedure and the verification commands in `docs/ops/base-images.md`.
  - [x] Gate passed: image `13 MiB` against `17 MiB` for the distroless
    base; smoke A/B on 5 000 documents and 200 fuzzy searches returned
    identical hits, ids and scores with equivalent time and RSS.
  - [x] DeepSeek review GO.

- [x] Lot 2 - GHCR tag contract, PR #42 (`54cfa38`).
  - [x] `dev` and `bench-dev` on pushes to `main`.
  - [x] `latest` and the semver tags on `v*` tags.
  - [x] `sha-*` and `bench-sha-*` tags unchanged, so the existing
    `sha-<full sha>` image handoff keeps working.
  - [x] DeepSeek review GO.

- [x] Lot 3a - Bench scripts ready for a busybox base, PR #45 (`df87a22`).
  - [x] Sub-second timing from bash 5 `$EPOCHREALTIME` instead of
    `date +%s%N`.
  - [x] RSS sampling from `/proc/<pid>/status` `VmRSS` instead of procps.
  - [x] `LC_ALL=C` pinned where sort order or numeric formatting matters.
  - [x] NDCG reduction without awk `log()`/`^`, so busybox `awk` can be
    built without libm; the comparison constants stay at `1e-15`.
  - [x] DeepSeek review GO.

- [x] Lot 3b - Bench-driver stage onto `base/toolbox-bash`.
  - [x] Verify availability and provenance of
    `ghcr.io/rhanka/base/toolbox-bash` (rhanka/base-images PR #6: toolbox
    plus `bash >= 5` and `libgcc`). Published 2026-12-18 by the k8s
    session; multi-arch index digest
    `sha256:2ace81963b35d1aa83ead8345077e47822c7ee8d762dbe49ec46a4e47482603d`,
    amd64 manifest `sha256:c88dac3725cb291b42008c05b0fc666181d90b3206c845352f922b588ab91eb9`.
    Pulled and inventoried on kiri: bash 5.3, busybox 1.38 applets, curl,
    jq, tar, gunzip, CA bundle (`SSL_CERT_FILE` set), libgcc_s; no wget,
    no gawk (neither is used any more). Also verified on kiri 2026-12-19
    in the pinned image as the default user: `id` = uid=65532(nonroot)
    gid=65532(nonroot); busybox applets `unzip` (/usr/sbin/unzip),
    `sleep`, `mktemp` present; `sleep 0.5` works (fractional sleep);
    `mktemp -d` as non-root creates /tmp/tmp.XXXX.
  - [x] Pin it by digest like `cc`, replacing the previous
    `debian:bookworm-slim@sha256:e67eeead…49ce0e` pin (already
    digest-pinned, not a floating tag) and the `TODO(base-images)`
    comment in the `Dockerfile`. Commit `50f30cf`:
    `FROM ghcr.io/rhanka/base/toolbox-bash:1@sha256:2ace8196…482603d`,
    apt RUN dropped, `USER root` added before the chmod (the base
    defaults to `USER 65532`), stage still ends as `USER 65532:65532`.
    `scripts/check-dockerfile-pins.sh` passes.
  - [x] Refresh `docs/ops/base-images.md`: the tag table, the digest
    pinning rule and the open item that used to say `bench-driver` pulls
    a floating tag. Commit `e271ce0`: table row now names the pinned
    toolbox-bash digest, the open item is removed, the CA paragraph
    covers both shipped bases.
  - [x] Smoke the bench path on the new stage: one `ndcg-gate` driver run
    and one `insee-bench` driver run, with the same summary shapes.
    Done on kiri 2026-12-19 without any local Rust build: throwaway
    image in `.tmp/lot3b/` FROM the pinned base, payload copied from
    `bench-sha-ce6339c3a9b1752402a41986db70e531e5f0d003`, every run
    under `--memory=4g --cpus=2` + `timeout --foreground`:
    - `ldd` (via the loader `--list`) + `--help` for `artillery_bench`,
      `bench_report`, `b1_oracle`: only libgcc_s/libm/libc/ld-linux
      needed, all present; all three print usage, rc=0.
    - `bash -n` clean on the four shipped scripts; `rss-sample.sh` real
      run writes a valid `surch.bench.rss.v1` envelope and its error
      paths return the documented exit codes (1/2).
    - insee-bench driver run: runtime `sha-ce6339c…` booted, `deces`
      bootstrapped from the shipped 10k fixture (mapping + bulk +
      refresh), `artillery_bench` 2:5,5:5,10:10 at 4 workers ->
      135 issued, 0 errors, p95 0.8 ms; `bench_report` summary.md shape
      identical to the old-base run (same tables, same SLO PASS lines).
    - ndcg-gate driver run (SciFact half; TREC-COVID needs the 171k
      corpus PVC and is deferred to CI): SciFact zip downloaded
      in-container, `scifact-ndcg.sh` A/B old debian vs new toolbox-bash
      against the same live Surch -> identical NDCG@10 0.6537,
      Recall@10 0.8033, 300/300 queries, bulk_ms 349.2 vs 345.5 (noise).
    - All smoke containers, the network and the smoke image removed
      afterwards; fleet lock held for the whole session.
    - The UID of the insee-bench / ndcg-gate kiri smoke runs was not
      recorded in the earlier evidence; the stage ends as
      `USER 65532:65532` and the base defaults to uid 65532, but no
      explicit `id` output from those two driver runs was captured.
    - Limitation found later by CI: the kiri smoke called the tools by
      absolute path (`/usr/local/bin/...`), so it did not catch that the
      base `PATH` excludes `/usr/local/bin` (see the fix round 2 entry
      below).
  - Build lane: vibe mistral-5-flash, review: agy Helium (owner order
    2026-12-19, 0 % Anthropic build). Helium review 2026-12-19: NO-GO on
    evidence/wording only (Dockerfile change sound, zero P0); this fix
    round addresses P1-1 (provenance gate evidence), P1-2 (no
    `pull_request` trigger in `docker-build.yml`), P2 (tool inventory,
    digest-pinning wording, `WORKDIR /work` noted as pre-existing
    follow-up).
  - [x] Fix round 2 (CI blocker + remaining Helium P2), commits
    `1df7b37` + plan updates:
    - CI blocker: `docker-build.yml` `workflow_dispatch` run
      `50571633413`, job `smoke`, failed with
      `/__w/_temp/....sh: line 2: b1_oracle: not found`, exit 127.
      Root cause: the `toolbox-bash` base sets
      `PATH=/usr/sbin:/sbin:/usr/bin:/bin` (no `/usr/local/bin`), so
      the binaries and scripts copied into `/usr/local/bin` were not
      on `PATH`. The kiri smoke called them by absolute path and missed
      it.
    - Fix: `ENV PATH=/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin` in
      the `bench-driver` stage of `Dockerfile` (commit `1df7b37`),
      keeping the base order after `/usr/local/bin`.
    - Bare-name invocations of `artillery_bench`, `bench_report`,
      `b1_oracle`, `rss-sample.sh`, `scifact-ndcg.sh`,
      `trec-covid-ndcg.sh`, `beir-ndcg.sh` inside the driver image,
      grepped across `deploy/k8s/`, `charts/`, `.github/workflows/`,
      `scripts/`: only `.github/workflows/docker-build.yml` (the
      `smoke` job's `b1_oracle --help`) calls a tool by bare name; all
      K8s Jobs in `deploy/k8s/jobs/` use absolute `/usr/local/bin/...`
      paths, `charts/` has no reference, and `scripts/bench/run-pair.sh`
      uses `$SCRIPT_DIR/...` (host-side, not in the image). All are
      covered by the `PATH` fix; no change needed there.
    - Remaining Helium P2 fixed in this round: the leftover "still says
      bench-driver pulls a floating tag" wording above (now past
      tense), the unrecorded UID of the kiri smoke runs (stated above),
      and the stale "plan update below" in Merge status (removed).

- [x] Lot 4 - Runtime digest update, PR #46 (`23ee7f7`).
  - [x] Bump `base/cc` to the next `rollout.json` `current.cc.digest` in a
    separate commit, following the documented bump procedure. Bumped
    `2026-12-14` to
    `sha256:f09262d6b8dfaa7b232b47ad2b1e32d87da25dd11eea4a72b7c55141fee66842`.
  - [x] Isolate the digest change in its own PR. Smoke A/B returned
    identical results.
- [x] PR #47 (`9c770e5`) switched bench readiness probes to `curl`.

## Gates

- [x] Runtime smoke on the new base: bootstrap, one `_bulk`, 200 fuzzy
  searches, identical hits/ids/scores against the previous base.
- [x] Image size not worse than the base it replaces.
- [x] Every shipped `FROM` names a tag for humans and a digest for the
  resolver; no stage pulls a floating tag. (bench-driver moved to the
  pinned toolbox-bash digest in Lot 3b; only the build-only `builder`
  stage keeps the official Rust image, also digest-pinned.)
- [x] toolbox-bash pinned digest verified through `cosign verify` and
  `cosign verify-attestation` against the base-images `build.yml` identity
  before it lands. (Verified on kiri 2026-12-19 by the conductor with
  cosign v3.0.2, identity
  `https://github.com/rhanka/base-images/.github/workflows/build.yml@refs/heads/main`,
  issuer `https://token.actions.githubusercontent.com`:
  `cosign verify ghcr.io/rhanka/base/toolbox-bash@sha256:2ace8196…482603d`
  exit 0 — transparency log claims verified, certificate verified against
  trusted CA; `cosign verify-attestation --type
  https://slsa.dev/provenance/v1` on the same index digest exit 0;
  `cosign verify-attestation --type spdxjson` on the amd64 manifest
  `sha256:c88dac37…8ab91eb9` exit 0.)

## Evidence

- `docs/ops/base-images.md` records the base per stage, the digest pinning
  rule, the bump and verification recipes, and the published tag table.
- PR #42 (`54cfa38`): runtime image `13 MiB` against `17 MiB` for the
  distroless base. Smoke A/B over 5 000 documents and 200 fuzzy searches
  kept hits, ids and scores identical with equivalent time and RSS.
- PR #45 (`df87a22`): the four bench scripts run without GNU coreutils,
  procps or gawk, which is the precondition for the `toolbox-bash` move.
- Lot 3b (branch `base-images-lot3b`, `50f30cf` + `e271ce0` + `1df7b37`):
  bench-driver on `toolbox-bash:1@sha256:2ace8196…482603d` with
  `/usr/local/bin` prepended to `PATH`. kiri smoke 2026-12-19, no
  local Rust build: binaries resolve libgcc_s/libm/libc only; insee-bench
  driver run (10k deces bootstrap + artillery_bench + bench_report) same
  summary shape as the old base; scifact-ndcg.sh A/B old vs new base
  identical NDCG@10 0.6537 / Recall@10 0.8033. TREC-COVID half of
  ndcg-gate deferred to CI (needs the 171k corpus PVC). The kiri smoke
  called the tools by absolute path and did not record the run UID.
- Lot 3b CI smoke failure and fix (fix round 2): `docker-build.yml`
  `workflow_dispatch` run `50571633413`, job `smoke`, failed with
  `b1_oracle: not found`, exit 127 — the base `PATH` excludes
  `/usr/local/bin`. Fixed by `ENV PATH=/usr/local/bin:…` in the
  bench-driver stage (commit `1df7b37`); the only bare-name caller
  inside the driver image is the `docker-build.yml` smoke step, all
  K8s Jobs use absolute paths. The conductor `workflow_dispatch`
  re-run on the branch passed: run `50576311383` on `dde22e1`, jobs
  build=success and smoke=success (`b1_oracle --help` + curl/jq probe
  of the runtime by digest, inside the real `bench-sha` image),
  candidate=skipped (box below ticked).
- Lot 3b provenance gate, run by the conductor on kiri 2026-12-19 with
  cosign v3.0.2 against the base-images `build.yml` identity
  (`https://github.com/rhanka/base-images/.github/workflows/build.yml@refs/heads/main`,
  issuer `https://token.actions.githubusercontent.com`):
  `cosign verify` on the toolbox-bash index digest
  `sha256:2ace8196…482603d` exit 0 (transparency log claims verified,
  certificate verified against trusted CA);
  `cosign verify-attestation --type https://slsa.dev/provenance/v1` on
  the same index digest exit 0; `cosign verify-attestation --type
  spdxjson` on the amd64 manifest `sha256:c88dac37…8ab91eb9` exit 0.
- Rollout source of truth: `current.<image>.digest` in the base-images
  `rollout.json`.

## Merge status

- [x] PR #42 merged to `main` at `54cfa38` on DeepSeek review GO.
- [x] PR #45 merged to `main` at `df87a22` on DeepSeek review GO.
- [x] PR #46 merged at `23ee7f7` and PR #47 at `9c770e5`.
- [x] Lot 3b implemented on branch `base-images-lot3b` (commits
  `50f30cf`, `e271ce0`, `1df7b37` + plan updates): bench-driver now on
  the pinned toolbox-bash digest with `/usr/local/bin` prepended to
  `PATH`, smoke green on kiri, CI smoke blocker (run `50571633413`)
  fixed, conductor `workflow_dispatch` re-run passed (run
  `50576311383` on `dde22e1`, build=success, smoke=success).
  Lot 3b done; merge pending PR #68.
  - [x] Before merge, the conductor runs `docker-build.yml` via
    `workflow_dispatch` on branch `base-images-lot3b` (there is no
    `pull_request` trigger: push to `main` + `workflow_dispatch` only),
    which builds the real `bench-sha-<sha>` image including the Rust
    builder stage. Done: run `50576311383` on `dde22e1`, jobs
    build=success, smoke=success (`b1_oracle --help` + curl/jq probe
    of the runtime by digest inside the real `bench-sha` image),
    candidate=skipped. Box ticked with the run id.
  - Pre-existing P2 follow-up, out of scope here: the bench-driver stage
    keeps `WORKDIR /work` (inherited from the old debian stage, commit
    `0b23a67`); decide whether the driver scripts expect that working
    directory.
  - The builder stage is digest-pinned to
    `rust:1.91.1-slim-bookworm@sha256:8514999d…7dc1a65` but has no digest
    entry of its own in the base-images `rollout.json` (out of scope
    here: it is build-only and never shipped).
