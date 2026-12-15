# Base images

Status: Track C. The Surch runtime image ships on the owner's hardened base
images from [`rhanka/base-images`](https://github.com/rhanka/base-images):
apko + Wolfi, cosign-signed (keyless, GitHub OIDC), SPDX SBOM and SLSA
provenance attestations, published on the public GHCR under
`ghcr.io/rhanka/base/*` (anonymous pull, no pull secret). The bench driver
image is not there yet (see Open items). No image carries a Python
interpreter, and this repository never adds one.

## Base per stage

| Stage | Base | Shipped | Why |
|---|---|---|---|
| `builder` | `rust:${RUST_VERSION}-slim-bookworm` | no | Build-only Rust toolchain; the official image is fine for a stage that never leaves CI. |
| `bench-driver` | `debian:bookworm-slim` | yes | Blocked on `bash` only: the bench scripts are busybox-safe (no GNU coreutils, no procps, no gawk) and `ghcr.io/rhanka/base/toolbox` ships no `bash`. Target base: `ghcr.io/rhanka/base/toolbox-bash` (see the `TODO(base-images)` comment in the `Dockerfile`). |
| `runtime` | `ghcr.io/rhanka/base/cc:glibc@sha256:f09262d6…ee66842` | yes | glibc, libgcc, libstdc++, libatomic, CA bundle, tzdata, uid/gid 65532, no shell, no package manager. |

Last runtime digest bump: `2026-12-14`, to
`ghcr.io/rhanka/base/cc:glibc@sha256:f09262d6…ee66842`, the
`current.cc.digest` that `rollout.json` publishes with `rollout` `2026-12-14`.
The previous pin stays reachable through git history.

The runtime image is the only one that runs as a service; `cc` replaces the
former `gcr.io/distroless/cc-debian12:nonroot` base and keeps the same
contract (glibc dynamic loader, `/etc/passwd` with uid 65532, CA trust store,
no shell). The `USER` is numeric (`USER 65532:65532`) so the image never
depends on a `nonroot` name resolving.

CA certificates: `base/cc` ships `ca-certificates-bundle` and sets
`SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt`, which covers outbound TLS
(S3 snapshot repositories, remote clusters). Surch links no OpenSSL (reqwest
and the AWS SDK use rustls) and `rustls-native-certs` honours `SSL_CERT_FILE`.
The image does not ship the per-hash `/etc/ssl/certs/<hash>.0` symlinks that
only OpenSSL-based clients scan.

## Digest pinning rule

- A `FROM` that ships names the moving tag for humans **and** a digest:
  `ghcr.io/rhanka/base/cc:glibc@sha256:…`. Docker resolves the digest, so a
  moved tag can never smuggle a different image into a build. Today this
  covers the `runtime` stage only: `bench-driver` still pulls
  `debian:bookworm-slim` by tag, until it can move to `base/toolbox-bash` (see
  Open items).
- The digest is the authority; the tag is for humans. `rollout.json` records
  `current.<image>` as `ref`, `track` (the moving tag: `glibc` for `cc`, `1`
  for `toolbox`, `26` for `node`), `digest`, `lockSha256`, `since` and
  `rollout`. Every entry in `rollouts[]` moves that `track` to a new digest,
  which is exactly why the build pins the digest and never the tag.
- Single source of truth: `current.<image>.digest` in
  [`rollout.json`](https://raw.githubusercontent.com/rhanka/base-images/main/rollout.json).
  `images/*/apko.yaml` and `images/*/apko.lock.json` describe what an image
  contains (use them to check a tool is available), never which version to pin.
- Never `latest`, never a bare tag, never a locally rebuilt base: a base that
  did not come out of the base-images pipeline has no signature and no
  attestation to verify.
- The base-images rollout policy is owner-driven (`policy` in `rollout.json`:
  at most one rollout per day, a security lane when a published digest has a
  fixable High/Critical, otherwise a routine rollout every 28 days). Surch
  follows; it does not pin a digest that `rollout.json` does not list.

## Bump a digest

1. Read the target digest and its provenance from the single source:

   ```bash
   ROLLOUT=https://raw.githubusercontent.com/rhanka/base-images/main/rollout.json
   curl -sSfL "$ROLLOUT" \
     | jq -r '.current.cc | "digest=\(.digest) since=\(.since) rollout=\(.rollout)"'
   ```

2. Verify the image before touching the `Dockerfile` (see the next section).
3. Replace the digest in the runtime `FROM` line of `Dockerfile`, keeping the
   tag: `ghcr.io/rhanka/base/cc:glibc@sha256:<new>`.
4. Open a PR. `docker-build.yml` republishes `dev` and `sha-<full sha>` on the
   default branch, so the bump is testable before it becomes a release.
5. Smoke the `dev` image: `GET /` and `GET /_cluster/health` on port 7700, one
   `_bulk`, and one S3 snapshot round-trip (take + restore) to prove the CA
   trust store and the glibc ABI both still work.
6. The next `v*.*.*` tag turns that `dev` digest into `latest` / semver.

Never bump several images in one PR: one digest per PR keeps the smoke and the
rollback unambiguous.

## Verify an image

From the base-images README (cosign v3.x, `jq`, and `crane` for step 3; no
registry login, no GitHub account: signatures and attestations are public):

```bash
IMAGE=ghcr.io/rhanka/base/cc
DIGEST=$(curl -sSfL https://raw.githubusercontent.com/rhanka/base-images/main/rollout.json | jq -r '.current.cc.digest')
IDENTITY=https://github.com/rhanka/base-images/.github/workflows/build.yml@refs/heads/main
ISSUER=https://token.actions.githubusercontent.com

# 1. Signature: this repository's build workflow on main, logged in Rekor.
cosign verify "$IMAGE@$DIGEST" \
  --certificate-identity "$IDENTITY" --certificate-oidc-issuer "$ISSUER"

# 2. Provenance (SLSA v1, GitHub artifact attestation).
cosign verify-attestation --type https://slsa.dev/provenance/v1 "$IMAGE@$DIGEST" \
  --certificate-identity "$IDENTITY" --certificate-oidc-issuer "$ISSUER"

# 3. SBOM attestation (SPDX); the per-architecture manifest carries the full one.
ARCH_DIGEST=$(crane digest --platform linux/amd64 "$IMAGE@$DIGEST")
cosign verify-attestation --type spdxjson "$IMAGE@$ARCH_DIGEST" \
  --certificate-identity "$IDENTITY" --certificate-oidc-issuer "$ISSUER"
```

Expected: `Verified OK` for the signature. A `verify-attestation` call prints no
`Verified OK`: when the attestation verifies it exits 0 and prints the verified
in-toto statement (one statement per call), and a mismatch is a non-zero exit.
`certificate-identity` must equal the base-images `build.yml` on `main`. Any
other identity means the digest was not produced by the owner's pipeline.

## Tags published by `docker-build.yml`

| Trigger | Runtime tags | Bench driver tags |
|---|---|---|
| push to the default branch (`main`) | `dev`, `sha-<full sha>` | `bench-dev`, `bench-sha-<full sha>` |
| tag `v*.*.*` | `latest`, `<semver>`, `<major>.<minor>`, `sha-<full sha>` | `bench-latest`, `bench-<semver>`, `bench-<major>.<minor>`, `bench-sha-<full sha>` |
| `workflow_dispatch` | `dev` + `sha-<full sha>` on the default branch, else `sha-<full sha>` | `bench-dev` + `bench-sha-<full sha>` on the default branch, else `bench-sha-<full sha>` |

`dev` / `bench-dev` are moving tags for pre-prod verification only; versions
and K8s manifests pin `sha-<full sha>` / `bench-sha-<full sha>`.

`sha-<full sha>` has more than one writer: `docker-build.yml` on `main` pushes
and manual runs, and `release.yml` on `v*.*.*` tags, where it publishes the
same `sha-<full sha>` on the multi-arch, cosign-signed runtime image. Those
tags are immutable by convention only: neither the registry nor the signature
stops a republish, so a consumer that needs strict immutability pins the
manifest digest (`ghcr.io/rhanka/surch@sha256:…`) instead of the tag.

## Open items

- `bench-driver` still uses `debian:bookworm-slim`, and `bash` is the only
  thing `base/toolbox` (busybox, `curl`, `jq`, `ca-certificates`, `tar`,
  busybox `awk`) lacks for it: every script in `scripts/bench/` is
  `#!/usr/bin/env bash`. Nothing the driver runs calls `wget` any more:
  the readiness probes in `deploy/k8s/jobs/*` and
  `deploy/bench-local/oracle-local.sh` use `curl -fsS`, so a busybox with
  no `wget` applet is enough. Those scripts no longer need GNU coreutils,
  procps or gawk: sub-second timing comes from bash 5 `$EPOCHREALTIME`, RSS
  sampling reads `VmRSS` from `/proc/<pid>/status`, and the NDCG reduction
  builds its `1/log2(rank+1)` discounts and `2^rel - 1` gains without awk
  `log()`/`^` (a busybox `awk` can be built without libm). Unblock by
  publishing a `toolbox-bash` variant in `rhanka/base-images`, then pin it
  by digest like the `cc` base.
- `docs/ops/packaging-plan.md` still records the distroless base decision; that
  page is a design record, this page is the current rule.
- The images are built by GitHub Actions only. Do not build or pull a base
  image on the owner's workstation (shared, saturated disk): use the
  `cosign verify` block above instead.
