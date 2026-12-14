# main Infra Plan

Track principal: E - infra K8s / poc-k8s
Branch: `main` until a dedicated infra branch is created
Owner: conductor / infra owner
Status: active GitHub oracle and VM qualification. Kubernetes runs and
manifests below document the retired benchmark lane.

## Finality

- [ ] Preserve diagnostics for Elasticsearch oracle runs and paired
  heavy benchmarks on the matchID VM bench.

## Scope

- [x] Historical Kubernetes scope:
  `.github/workflows/ci-k8s.yml`, `docs/ops/k8s-ci.md`.
- [x] Retire `ci-k8s` as of 2026-11-16. `es-oracle` runs on GitHub
  runners. The only Kapsule node serves matchID production, and
  heavy Surch benchmarks go through the matchID session on the VM bench.
- [x] Image handoff issue fixed locally for next commit:
  `ci-k8s.yml`, `docker-build.yml`, and `release.yml` use
  `ghcr.io/rhanka/surch:sha-<full commit SHA>`.
- [x] Historical `make bench-k8s` and image preflight printed the command
  path for the Kubernetes lane.
- [x] Evidence source: GitHub Actions runs, pod diagnostics, and
  workflow artefacts.
- [x] Surch tenant quota bump applied live from `poc-k8s` HEAD
  `980d58d`: `requests.cpu=1500m`, `requests.memory=1Gi`,
  `limits.cpu=4500m`, `limits.memory=6Gi`, `PVC=3/3`, `pods=0/5`.

## Merge State

- [x] Fail-fast GHCR preflight merged to `main`: `23e60b8`.
- [x] Full-SHA image handoff merged to `main`: `5c25463`.
- [x] Docker builder toolchain moved from `rust:1.88` to
  `rust:1.91.1` after `docker-build` run `26057290880` failed on AWS
  dependency MSRV.
- [x] K8s Job manifests consume the `sha-<full commit SHA>` GHCR tag
  that `docker-build.yml` actually publishes.
- [x] `ci-k8s` run `26058595173` proved the GHCR image handoff for
  `sha-236980c600a60c40a8f28e2c433558c59ec5d5f7` and preserved the
  failure artifact.
- [x] Wait loop now fails early on pod phase `Failed`, terminal
  waiting / terminated reasons, and non-zero container exits instead of
  relying only on Job conditions.
- [x] Docker build publishes a shell-capable benchmark driver image as
  `ghcr.io/rhanka/surch:bench-sha-<full commit SHA>` while keeping the
  default runtime image distroless.
- [x] `docker-build` run `26063701483` kept the runtime image green but
  failed the bench-driver stage because `.dockerignore` excluded
  `scripts/bench/scifact-ndcg.sh`.
- [x] `.dockerignore` now re-includes only the K8s SciFact gate script
  needed by the bench-driver image.
- [x] `docker-build` run `26064128510` published both runtime and
  bench-driver images for `6a493e0`.
- [x] `ci-k8s` run `26064198159` proved both GHCR images are pullable
  by K8s, the Pod reaches Running, and `ndcg-driver` reaches benchmark
  execution then exits `0` after reaching the report-write path.
- [x] The remaining run `26064198159` blocker is Job completion
  semantics: regular engine sidecars kept the Pod running after the
  driver finished, so the Job timed out at 30 min.
- [x] `scifact-ndcg.sh` now writes generated bulk NDJSON to a temporary
  file when the BEIR corpus mount is read-only and fails closed on
  shell, `jq`, or `curl` errors.
- [x] `ndcg-gate` and `insee-bench` use the bench driver image for
  shell/scripts/tools; the Surch sidecar keeps the runtime image.
- [x] `ndcg-gate` and `insee-bench` now declare Surch and the reference
  engine as restartable init-container sidecars, so the Job can complete
  when the benchmark driver exits.
- [x] The reference engine sidecar now has a per-container `1000:1000`
  security context.
- [x] `make bench-k8s` prints the runtime and bench driver tags before
  dispatch.
- [x] `f6687db` made `ndcg-gate` emit a human summary and added `tar` to
  the bench-driver image. `docker-build` run `26066037314` published
  the images and `ci-k8s` run `26066084990` proved Job completion, but
  still showed no copied benchmark summary because the completed driver
  container was no longer execable by `kubectl cp`.
- [x] `09d1f15` added a log-backed report fallback for `ndcg-gate` and
  `insee-bench`; marked driver logs can now reconstruct
  `<job>.summary.md` after Job completion.
- [x] `docker-build` run `26066406292` published runtime and bench
  driver images for `09d1f15`.
- [x] `ci-k8s` run `26066458910` completed `ndcg-gate` in 5m34s with
  `SuccessCriteriaMet=True`, `Complete=True`, and artifact
  `k8s-bench-ndcg-gate-09d1f15dedb3e176ae6a9d5f89ef49100496776f`
  containing the reconstructed benchmark summary and report index.
- [x] Verification run recorded: `ci-k8s` `26038117579` failed in 16s
  on missing image, replacing 30m timeout pattern.
- [x] `main` CI after latest integration was green: `26038398172`.
- [x] `ci` cargo-test job now has `timeout-minutes: 20` after run
  `26193965044` exposed an open-ended testcontainer hang.
- [x] `ci-k8s` heavy run reports Job `Complete=True`.
  - [x] Diagnose image contract mismatch between GHCR preflight and
    rendered Job manifests.
  - [x] Diagnose next runtime blockers: Surch distroless driver image
    has no `/bin/sh`; reference engine entrypoint exits under the
    pod-level `65532:65532` security context.
  - [x] Prove `ndcg-driver` benchmark execution with run `26064198159`.
  - [x] Diagnose sidecar completion blocker from run `26064198159`.
  - [x] Prove restartable sidecar manifests on GitHub Actions:
    `ci-k8s` runs `26065662879`, `26066084990`, and `26066458910`.

## Lots

### Current VM qualification

- [x] Record run G as cold paired VM evidence in
  [mvp-matchid.md](mvp-matchid.md#december-performance-qualification).
  The warm passes are invalid because the harness left the response
  cache enabled.
- [ ] Carry the next VM request through matchID. Preserve cold-pass
  `io.stat`, use `request_cache=false` and include the 2 CPU / 2 GiB
  tier for the workloads tracked in the matchID plan. Open-load engine
  qualification is tracked as E10 in [exec-lot.md](exec-lot.md).

### Historical Kubernetes lots

- [x] Lot 0 - Baseline and constraints
  - [x] Confirm infra surface:
    `.github/workflows/ci-k8s.yml`, `deploy/k8s/jobs/`,
    `docs/ops/k8s-ci.md`.
  - [x] Triage timeout run `26035416237`.
  - [x] Identify root cause: GHCR image missing, pod stuck in
    image-pull failure.

- [x] Lot 1 - Fail-fast missing image
  - [x] Add GHCR image preflight.
  - [x] Fail on terminal pod errors instead of waiting for timeout.
  - [x] Update docs.
  - [x] Commit main: `23e60b8`.
  - [x] Verify with run `26038117579`.

- [x] Lot 2 - Image handoff
  - [x] Align image tag convention between `docker-build.yml`,
    `release.yml`, and `ci-k8s.yml`.
  - [x] Align rendered Job images with the same `sha-<full commit SHA>`
    tag convention.
  - [x] Make `make bench-k8s` print the exact image tag it expects.
  - [x] If the tag is missing, print the exact remediation command:
    trigger `docker-build.yml` for the same ref, then rerun `ci-k8s`.
  - [x] Keep the missing-image preflight fail-fast.
  - [x] Commit main: `5c25463`.
  - [x] Gate 1: missing image fails fast with actionable message.
  - [x] Gate 2a: existing image reaches pod startup instead of image
    pull failure; run `26058595173`.
  - [x] Gate 2b: existing image reaches benchmark execution after the
    driver/security-context runtime fixes.
  - [x] Gate 2c: restartable sidecar manifests allow Job
    `Complete=True` after driver exit.

- [x] Lot 3 - Heavy-run standardisation
  - [x] Keep Docker builder MSRV aligned with locked dependencies before
    dispatching `ci-k8s`.
  - [x] Preserve diagnostics and artefacts on failure; run
    `26058595173` uploaded
    `k8s-bench-ndcg-gate-236980c600a60c40a8f28e2c433558c59ec5d5f7`.
  - [x] Make the wait loop fail early on terminal pod/container states.
  - [x] Provide a shell-capable benchmark driver image/stage for
    `ndcg-gate` and `insee-bench`.
  - [x] Fix the Docker build context so the bench-driver stage can copy
    `scripts/bench/scifact-ndcg.sh`; first failing run:
    `26063701483`.
  - [x] Move the reference engine sidecar to a compatible per-container
    security context.
  - [x] Move engine sidecars to restartable init containers so Jobs can
    complete after the benchmark driver exits.
  - [x] Make the SciFact driver compatible with read-only BEIR PVCs and
    fail closed on HTTP/script errors.
  - [x] Make `bench-k8s` print the runtime and bench driver image
    contracts before dispatch.
  - [x] Make `ndcg-gate` publish a human benchmark summary into the
    uploaded artifact even when post-completion `kubectl cp` cannot
    read `/reports` from the terminated driver container.
  - [x] Preserve best-effort Kubernetes metrics snapshots in the
    `ci-k8s` artifact with `<job>.pods.top.txt` and
    `<job>.nodes.top.txt`; metrics API errors are captured in the files
    without changing the Job verdict.
  - [x] Add wait-loop Kubernetes metrics samples with
    `<job>.pods.top.samples.txt` and `<job>.nodes.top.samples.txt` after
    `ci-k8s` run `26200481514` showed post-completion top snapshots can
    be too late for completed Pods.
  - [x] Diagnose `ci-k8s` run `26201223312`: `insee-bench` produced a
    benchmark summary, live pod samples, and final
    `SuccessCriteriaMet=True` / `Complete=True`, but the wait loop
    false-failed on expected restartable init-container sidecar exits
    after the driver exited `0`.
  - [x] When a Job pod reaches `phase=Succeeded`, wait for
    `condition=complete` before evaluating terminal sidecar exits, so
    fail-closed startup/runtime checks remain active without masking a
    successful Job.
  - [x] Re-run `insee-bench` after the sidecar-completion wait-loop fix
    and count the run only if it uploads the benchmark summary, Job
    conditions, pod diagnostics, and live pod metrics samples. Runs
    `26202012197`, `26202652997`, `26203320060`, and `26204062094`
    passed with summaries, Job conditions, pod diagnostics, and live pod
    metrics samples; the final repeated Track A proof is the stable
    `61a13f8` triplet.
  - [x] Make default `ci` fail-closed with a 20 minute cargo-test
    timeout.
  - [x] Apply the Surch tenant ResourceQuota bump required by the
    TREC-COVID `ndcg-gate` path: live quota now allows
    `limits.memory=6Gi` instead of the previous `3Gi`.
  - [x] `ci-k8s` served as the standard burst / large-corpus path: the
    paired-RSS `ndcg-gate` run promoted as
    `docs/ops/bench-reports/2026-05-23-ndcg-gate-7Gi-RSS-K8s/`
    (run `26340177506`, `137b352`) carries the full SciFact +
    TREC-COVID gate, `surch.bench.rss.v1` envelopes for both
    engines, Job conditions, pod describe, live metrics samples and
    cluster events in a single artifact rebuilt from driver-log
    markers after Job completion. Track B's last leaf closes in the
    same commit.
  - [x] Wait-loop now tolerates `exit=143` (SIGTERM) on
    restartable init container sidecars (`04fde72`): when the
    bench driver finishes, the kubelet kills Surch + OpenSearch
    sidecars with SIGTERM as a normal graceful-stop signal. The
    previous regex flagged any non-zero exit code as a failure and
    short-circuited the wait loop seconds before the Job reached
    `Complete=True`. Real failures (exit codes 1, 2, 137=OOMKilled,
    ...) still fail closed. Confirmed on `ndcg-gate` run
    `26350556060` (Lot 1 incremental bulk fix proof).
  - [x] Turn `make bench-k8s` into a real entry point.

- [x] Lot N - Closure
  - [x] Update this plan and `PLAN.md` for the K8s gate proof.
  - [x] Record run ids and artefact paths for `ndcg-gate`.
