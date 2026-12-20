# Base images

Status: Track C. The Surch runtime and bench-driver images ship on the
owner's hardened base images from [`rhanka/base-images`](https://github.com/rhanka/base-images):
apko + Wolfi, cosign-signed (keyless, GitHub OIDC), SPDX SBOM and SLSA
provenance attestations, published on the public GHCR under
`ghcr.io/rhanka/base/*` (anonymous pull, no pull secret). No image
carries a Python interpreter, and this repository never adds one.

## Base per stage

| Stage | Base | Shipped | Why |
|---|---|---|---|
| `builder` | `rust:1.91.1-slim-bookworm@sha256:8514999d…7dc1a65` | no | Build-only Rust toolchain; the official image is fine for a stage that never leaves CI. |
| `bench-driver` | `ghcr.io/rhanka/base/toolbox-bash:1@sha256:2ace8196…482603d` | yes | Wolfi busybox + bash >= 5 + curl + jq + CA bundle + libgcc. Covers every tool the bench scripts and driver args use (bash 5 `$EPOCHREALTIME`, busybox awk without libm, curl, jq, tar, gunzip, unzip, fractional `sleep`, non-root `mktemp`); the three Rust binaries link only libgcc_s/libm/libc (rustls, no OpenSSL). The base defaults to `USER 65532`, so the stage runs its chmod as root first. |
| `runtime` | `ghcr.io/rhanka/base/cc:glibc@sha256:f09262d6…ee66842` | yes | glibc, libgcc, libstdc++, libatomic, CA bundle, tzdata, uid/gid 65532, no shell, no package manager. |

Last runtime digest bump: `2026-12-14`, to
`ghcr.io/rhanka/base/cc:glibc@sha256:f09262d6…ee66842`, the
`current.cc.digest` that `rollout.json` publishes with `rollout` `2026-12-14`.
The previous pin stays reachable through git history.

Bench-driver base: `ghcr.io/rhanka/base/toolbox-bash:1@sha256:2ace8196…482603d`,
published `2026-12-18` by the k8s session (rhanka/base-images PR #6), the
`current.toolbox-bash.digest` in `rollout.json`. Multi-arch index; the
amd64 manifest is `sha256:c88dac37…8ab91eb9`. It replaces the previous
`debian:bookworm-slim@sha256:e67eeead…49ce0e` pin (already digest-pinned,
not a floating tag) + an apt list (bash, ca-certificates, curl, gawk,
jq, libssl3, tar, wget): the base ships bash >= 5, busybox applets, curl,
jq, the CA bundle and libgcc, and nothing the driver runs needs wget,
gawk or libssl (the Rust binaries use rustls).

Tool inventory verified on kiri 2026-12-19 in the pinned toolbox-bash
image as the default user: `id` = uid=65532(nonroot) gid=65532(nonroot);
busybox applets `unzip` (/usr/sbin/unzip), `sleep`, `mktemp` present;
`sleep 0.5` works (fractional sleep); `mktemp -d` as non-root creates
/tmp/tmp.XXXX. Provenance verified the same day by the conductor with
cosign v3.0.2 (see the verify block below): `cosign verify` on the index
digest exit 0 (transparency log claims verified, certificate verified
against trusted CA), `cosign verify-attestation --type
https://slsa.dev/provenance/v1` on the same index digest exit 0,
`cosign verify-attestation --type spdxjson` on the amd64 manifest exit 0.

The runtime image is the only one that runs as a service; `cc` replaces the
former `gcr.io/distroless/cc-debian12:nonroot` base and keeps the same
contract (glibc dynamic loader, `/etc/passwd` with uid 65532, CA trust store,
no shell). The `USER` is numeric (`USER 65532:65532`) so the image never
depends on a `nonroot` name resolving.

CA certificates: both shipped bases (`base/cc` and `base/toolbox-bash`)
ship `ca-certificates-bundle` and set
`SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt`, which covers outbound TLS
(S3 snapshot repositories, remote clusters). Surch links no OpenSSL (reqwest
and the AWS SDK use rustls) and `rustls-native-certs` honours `SSL_CERT_FILE`.
The image does not ship the per-hash `/etc/ssl/certs/<hash>.0` symlinks that
only OpenSSL-based clients scan.

## Digest pinning rule

- Every external image used in `FROM`, `COPY --from=` or
  `RUN --mount=...,from=...` requires a literal tag and SHA256 index
  digest. Local stages and `scratch` require no registry pull. Run
  `scripts/check-dockerfile-pins.sh` for all Dockerfiles including the
  archive. The offline check validates syntax only.
  Resolve Rust and Debian with `docker buildx imagetools inspect <image:tag>`
  and check the platforms listed in `IMAGE_PLATFORMS` in
  [docker-build.yml](../../.github/workflows/docker-build.yml). Use the top-level digest.
- For the owner's runtime base the digest is authoritative. `rollout.json` records
  `current.<image>` as `ref`, `track` (the moving tag: `glibc` for `cc`, `1`
  for `toolbox` and `toolbox-bash`, `26` for `node`), `digest`, `lockSha256`,
  `since` and `rollout`. Every entry in `rollouts[]` moves that `track` to a
  new digest, which is exactly why the build pins the digest and never the tag.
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
4. After merge, check the `docker-build.yml` smoke for the commit.
5. Exercise `GET /`, `GET /_cluster/health`, one bulk and one S3 snapshot
   round-trip in staging before release.
6. Follow [release verification](release-verification.md) for promotion.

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

## Publication

`docker-build.yml` owns the runtime `sha-<full sha>` and the driver's
`bench-sha-<full sha>` on main and manual branch builds. Only
`release.yml` promotes the runtime to an exact version. See the
[release runbook](release-verification.md) for the signed manifest,
digest verification and persistent Helm install.

## Open items

- `docs/ops/packaging-plan.md` still records the distroless base decision; that
  page is a design record, this page is the current rule.
- The images are built by GitHub Actions only. Do not build or pull a base
  image on the owner's workstation (shared, saturated disk): use the
  `cosign verify` block above instead.
