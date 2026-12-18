#!/usr/bin/env bash
# Only docker-build can build the runtime. Release promotes that exact index.
set -euo pipefail
build=.github/workflows/docker-build.yml
release=.github/workflows/release.yml
if grep -En 'type=semver|value=latest|^    tags:' "$build" ||
   grep -En 'docker/(build-push|metadata)-action|docker[[:space:]]+(buildx[[:space:]]+)?build[[:space:]]|:latest|type=sha' "$release"; then
  echo "Conflicting release image publishers" >&2
  exit 1
fi
grep -Fq 'target: runtime' "$build"
grep -Fq 'platforms: linux/amd64,linux/arm64' "$build"
grep -Fq 'sha-${{ github.sha }}' "$build"
grep -Fq 'docker buildx imagetools create' "$release"
grep -Fq 'release-manifest.json' "$release"

grep -Fq 'needs: [build, smoke]' "$build"
grep -Fq 'name: release-candidate-${{ github.sha }}' "$build"
grep -Fq 'name: release-candidate-${{ github.sha }}' "$release"
grep -Fq 'run-id: ${{ steps.build.outputs.run }}' "$release"
grep -Fq 'scripts/check-release-candidate.sh' "$release"
# The full rehearsal must precede keyless signing. Then verify those
# signatures on the commit tag before a version can be visible.
awk '
  /scripts\/verify-release.sh --candidate/ { verified=NR }
  /cosign sign --yes "\$ref"/ { signed=NR }
  /scripts\/verify-release.sh --commit/ { checked=NR }
  /docker buildx imagetools create/ { promoted=NR }
  /uses: softprops\/action-gh-release/ { published=NR }
  END { exit !(verified && verified < signed && signed < checked &&
               checked < promoted && promoted < published) }
' "$release"
grep -Fq 'workflow_dispatch:' "$release"
grep -Fq 'minisign -G -W' "$release"
grep -Fq 'cosign generate-key-pair' "$release"
grep -Fq 'COSIGN_REPOSITORY: localhost:5500/surch' "$release"
grep -A3 '^  publish-release:' "$release" | grep -Fq "if: github.event_name == 'push' && github.ref_type == 'tag'"
rust=$(sed -nE 's/^FROM rust:([0-9.]+)-.*/\1/p' Dockerfile)
for workflow in "$build" "$release" .github/workflows/ci.yml; do
  if grep -E '^[[:space:]-]+uses:' "$workflow" | grep -Ev '@[0-9a-f]{40} # v[0-9]'; then
    echo "Unpinned action in $workflow" >&2
    exit 1
  fi
  if [[ $workflow != "$build" ]]; then
    grep -Fxq "  RUSTUP_TOOLCHAIN: '$rust'" "$workflow"
  fi
done
