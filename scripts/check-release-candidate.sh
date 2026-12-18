#!/usr/bin/env bash
# Only the digest from the tested artifact may enter the release manifest.
set -euo pipefail
digest=$(jq -ers --arg sha "$GITHUB_SHA" --arg image "$IMAGE" '
  select(length == 1) | .[0] |
  select(keys == ["commit","digest","image"] and .commit == $sha and .image == $image) |
  .digest | select(test("^sha256:[0-9a-f]{64}$"))' "$1")
observed=$(docker buildx imagetools inspect --format '{{json .Manifest}}' "$IMAGE:sha-$GITHUB_SHA" |
  jq -er .digest)
if [[ $observed != "$digest" ]]; then
  echo "Commit tag resolves to $observed, smoke tested $digest" >&2
  exit 1
fi
