#!/usr/bin/env bash
set -euo pipefail
guide=docs/ops/release-verification.md
failed=0
for term in scripts/verify-release.sh release-manifest.json SHA256SUMS.minisig verification.txt \
  '--target all' 'Wolfi' IMAGE_PLATFORMS 'linux/amd64' '--prefer-index=false' \
  'terminationGracePeriodSeconds' 'helm upgrade --install' image.digest persistence.storageClass persistence.size SURCH_DATA_DIR /var/lib/surch; do
  if ! grep -Fq -- "$term" "$guide"; then
    echo "$guide missing $term" >&2
    failed=1
  fi
done
exit "$failed"
