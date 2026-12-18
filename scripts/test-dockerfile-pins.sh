#!/usr/bin/env bash
set -euo pipefail
work=$(mktemp -d "${TMPDIR:-$PWD}/pins.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
pinned="example.org/base:1@sha256:$(printf 'a%.0s' {1..64})"
file=$work/Dockerfile
printf 'from --platform=linux/amd64 %s AS base\n' "$pinned" > "$file"
for line in 'COPY --from=alpine:3 /a /b' 'RUN --mount=from=alpine,target=/mnt true' \
  'RUN --mount=type=bind,from=bad:latest,target=/x true' 'FROM unpinned'; do
  if scripts/check-dockerfile-pins.sh <(cat "$file"; echo "$line"); then
    echo "Accepted $line" >&2
    exit 1
  fi
done
cat >> "$file" <<EOF
FROM base AS next
COPY --from=base /a /b
COPY --from=0 /a /b
COPY --from=$pinned /a /b
RUN --mount=type=bind,from=base,target=/x \\
    --mount=from=$pinned,target=/y true
EOF
scripts/check-dockerfile-pins.sh "$file"

# Exercise default recursive discovery in an isolated tree.
checker=$PWD/scripts/check-dockerfile-pins.sh
cd "$work"
git init -q
mkdir nested
"$checker"
for name in Dockerfile Dockerfile.test test.Dockerfile; do
  printf 'FROM alpine:latest\n' > "nested/$name"
  if "$checker"; then echo "Missed nested/$name" >&2; exit 1; fi
  mv "nested/$name" rejected
done
