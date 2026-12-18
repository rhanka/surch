# Base Images Plan

- Primary track: C - ops / packaging / snapshots.
- Branch: `main` through the runtime repin (#46) and probe update (#47).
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

- [ ] Lot 3b - Bench-driver stage onto `base/toolbox-bash`.
  - [ ] Verify availability and provenance of
    `ghcr.io/rhanka/base/toolbox-bash` (rhanka/base-images PR #6: toolbox
    plus `bash >= 5` and `libgcc`).
  - [ ] Pin it by digest like `cc`, replacing `debian:bookworm-slim` and
    the `TODO(base-images)` comment in the `Dockerfile`.
  - [ ] Refresh `docs/ops/base-images.md`: the tag table, the digest
    pinning rule and the open item that still says `bench-driver` pulls a
    floating tag.
  - [ ] Smoke the bench path on the new stage: one `ndcg-gate` driver run
    and one `insee-bench` driver run, with the same summary shapes.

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
- [ ] Every shipped `FROM` names a tag for humans and a digest for the
  resolver; no stage pulls a floating tag.
- [ ] Each pinned digest verified through `cosign verify` and
  `cosign verify-attestation` against the base-images `build.yml` identity
  before it lands.

## Evidence

- `docs/ops/base-images.md` records the base per stage, the digest pinning
  rule, the bump and verification recipes, and the published tag table.
- PR #42 (`54cfa38`): runtime image `13 MiB` against `17 MiB` for the
  distroless base. Smoke A/B over 5 000 documents and 200 fuzzy searches
  kept hits, ids and scores identical with equivalent time and RSS.
- PR #45 (`df87a22`): the four bench scripts run without GNU coreutils,
  procps or gawk, which is the precondition for the `toolbox-bash` move.
- Rollout source of truth: `current.<image>.digest` in the base-images
  `rollout.json`.

## Merge status

- [x] PR #42 merged to `main` at `54cfa38` on DeepSeek review GO.
- [x] PR #45 merged to `main` at `df87a22` on DeepSeek review GO.
- [x] PR #46 merged at `23ee7f7` and PR #47 at `9c770e5`.
- [ ] Complete Lot 3b under [C2](finalisation.md). The driver still uses
  `debian:bookworm-slim` and the builder also lacks a digest.
