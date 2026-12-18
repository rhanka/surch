# Verify a release and deploy with persistence

Start from a trusted checkout of Surch. Obtain the maintainer's minisign
public key independently and compare it with `surch.pub`. The placeholder
in the initial checkout cannot verify a release. Before the first tag,
the maintainer must replace it with the public key corresponding to the
existing CI secrets `MINISIGN_PRIVATE_KEY` (base64) and `MINISIGN_PASSWORD`.
Keep private key material outside the repository.

## Rehearse before the first tag

After the main build passes, select **Actions → release → Run workflow**
on that main commit. Manual runs always use `v0.0.0-rehearsal` and
temporary minisign and cosign keys, even when dispatched on a tag. They
package the five targets, generate the SBOM, sign the inventory, read
the tested GHCR digest and run the full verifier using a loopback
registry for signatures. Inspect `candidate-verification.txt` in the
`dry-run-evidence` Actions artifact for PASS. No production signing,
registry writes outside the runner or GitHub Release creation occurs.
A rehearsal cannot validate the real key or keyless workflow identity.

## What gets released

Wait for `docker-build.yml` to succeed on the exact commit before tagging
it. Main pushes and manual branch builds publish the runtime
`sha-<full commit>` and driver `bench-sha-<full commit>` for **linux/amd64**
only. The smoke job runs the driver's help command and probes the runtime
by digest. The driver is a benchmark tool outside the signed release.

`IMAGE_PLATFORMS` in [docker-build.yml](../../.github/workflows/docker-build.yml)
sets the platform list for both images. Kapsule and the OVH benchmark VMs
use amd64. To restore arm64, add a native arm64 runner, extend the list
and update `scripts/check-release-workflows.sh`. Avoid QEMU for Rust
compilation. The five standalone binary targets are independent of this list.

Only a successful main push records the smoke-tested runtime digest in
the immutable Actions artifact `release-candidate-<sha>` (90 days or
the repository retention limit). Tag within this window. On a version
tag such as `v1.2.3`, `release.yml` requires a unique successful main
push run of `docker-build.yml` for that exact SHA. Missing or ambiguous
evidence, a different repository or commit, or a moved `sha-<commit>`
tag stops publication. Manual builds cannot supply release evidence.
The recorded digest enters `release-manifest.json` and is promoted to
`ghcr.io/rhanka/surch:1.2.3`. This top-level digest can identify a single
image manifest or an index containing the amd64 image and BuildKit
attestations. Buildx uses `--prefer-index=false` to preserve either form
without wrapping a single manifest. A conflicting version is rejected.
Deploy only the verified digest.
No workflow updates `latest`, major/minor aliases or `dev`.

Before any keyless signing, a read-only job checks every signed asset
against the commit tag and verifies ephemeral cosign signatures and
attestations stored only on loopback. On PASS the publisher signs the
same digest with its workflow identity, repeats full verification against
the commit tag, then creates the version and verifies it again before
creating the GitHub Release. The Actions artifact `release-evidence-<sha>`
retains the manifest and the human-readable `verification.txt` when
available, including on verifier failure. Both files ship with a successful
release. The transcript documents the CI run. Recheck the assets yourself.

## What the SBOM proves

The signed `surch-sbom-<tag>.cdx.json` is the **Cargo dependency
inventory for the surch-api workspace member** at the release commit.
In the Linux verification job, `cargo-cyclonedx 0.5.7` runs with
`--format json --spec-version 1.5 --all --target all`. It generates
workspace member reports across targets. Only `crates/surch-api/bom.json`
ships. The keyless CycloneDX attestation binds that JSON predicate to
the SHA256 of the smoke-tested runtime image. The verifier checks
the subject digest and compares the predicate to the signed download
as JSON. `verification.txt` is an unsigned diagnostic outside SHA256SUMS.

The dependency graph can include target-specific crates absent from a
given binary. There is no inspection of image layers, Wolfi packages,
linked libraries or individual archives, and no claim of reproducible
binary provenance. For the separate per-architecture base image SPDX
attestations, see [base image verification](base-images.md#verify-an-image).

## Verify the public assets

Use Linux with Bash, curl, GNU coreutils, awk, grep, GNU tar, xz, cmp,
jq, minisign, Docker Buildx and cosign 2.4 (CI uses 2.4.1). The registry
and Sigstore must be reachable. Run from the repository root and replace
the example tag with the release to deploy.

```bash
set -euo pipefail
tag=v1.2.3
mkdir -p evidence
SURCH_WORKDIR="$PWD/evidence" scripts/verify-release.sh "$tag" 2>&1 |
  tee "evidence/$tag-verification.txt"
```

The verifier prints the fresh download directory and retains it. For an
existing download, pass the directory containing the files as the second
argument. Set `SURCH_PUBKEY` to an independently trusted key file if
needed. Forks can set `SURCH_REPO=owner/surch` and `SURCH_IMAGE` to the
untagged registry path. The default repository is `rhanka/surch`.

A successful transcript ends in `PASS` with the tag and digest reference.
Any failure stops verification. Inspect the last stage marked `FAIL`.

1. The signed inventory covers five `surch-api-<target>.tar.xz` archives
   and their individual `.minisig` files, `surch.pub`, the manifest and
   `surch-sbom-<tag>.cdx.json`. Targets are `x86_64-unknown-linux-gnu`,
   `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-gnu`,
   `x86_64-apple-darwin` and `aarch64-apple-darwin`.
2. Minisign authenticates `SHA256SUMS` using `SHA256SUMS.minisig` and
   authenticates each archive. All hashes must match. Each archive must
   contain exactly the executable `surch-api`, `LICENSE` and `README.md`
   under its target-specific directory.
3. The CycloneDX JSON must have components. The manifest must identify
   the requested tag, commit SHA, image repository and one SHA256 digest.
   Buildx resolves the published version independently. A mismatch blocks
   deployment even if individual files have valid signatures.
4. Cosign verifies the signature and CycloneDX attestation for the same
   digest with the GitHub Actions OIDC issuer and the exact release workflow
   identity at that Git tag. The attested SBOM must equal the downloaded one.

For an image-only diagnostic, use
`scripts/verify-release.sh ghcr.io/rhanka/surch:1.2.3`. This omits the
release inventory and manifest checks and cannot qualify a deployment.

## Deploy one persistent writer

Set `assets` to the exact directory printed above. The following example
rechecks it and deploys to the current Kubernetes context. Select a
StorageClass available in the target namespace or omit the class setting
to use the cluster default. Adjust the sample capacity and chart resource
requests and limits to the index, merge headroom and workload.

```bash
set -euo pipefail
tag=v1.2.3
assets="$PWD/evidence/surch-$tag.REPLACE_ME"
scripts/verify-release.sh "$tag" "$assets"
digest=$(jq -er .digest "$assets/release-manifest.json")
repository=$(jq -er .image "$assets/release-manifest.json")
values=(--set-string "image.repository=$repository" --set-string "image.digest=$digest"
        --set persistence.storageClass=fast --set persistence.size=50Gi)
helm lint charts/surch "${values[@]}"
helm template surch charts/surch "${values[@]}"
helm upgrade --install surch charts/surch "${values[@]}" --wait --timeout 12m
kubectl get pvc surch
kubectl rollout status deployment/surch
```

The chart runs a single Deployment with `Recreate`, so upgrades incur
downtime while the old writer releases its lock. A ReadWriteOnce PVC
mounts at `/var/lib/surch`, the value of `SURCH_DATA_DIR`. The volume
must be writable by group 65532 and support file locking, hard links and
atomic rename. See [persistence](persistence.md) for commit and reopen
semantics. On SIGTERM the server drains HTTP requests and commits all
persistent indexes. Set `terminationGracePeriodSeconds` (default 120)
above the measured total for your volume.

Startup and readiness query `GET /_cat/indices?h=index` to read the open
catalog. The server starts handling HTTP only after every committed
index has reopened. A corrupt index aborts startup. An empty catalog is
valid. This probe cannot tell whether an application-specific restore
has loaded the expected documents. Liveness uses `GET /`.
The default startup budget is 120 attempts every 5 seconds with a
3-second timeout per attempt. For a slow reopen use, for example,
`--set probes.startup.failureThreshold=360,probes.startup.timeoutSeconds=5`
for about 30 minutes. Increase Helm's `--timeout` to cover shutdown
and startup together.

For a staging persistence check, write a known document, refresh its
index, restart the Deployment and read the document after readiness.
Check that the PVC stayed bound. The chart marks its PVC for retention
on uninstall. To attach a retained claim on a fresh install, use
`--set persistence.existingClaim=<claim-name>` in place of the class
and size settings. Ensure the previous writer has stopped first.
Keep separate backups before upgrades or storage changes.
