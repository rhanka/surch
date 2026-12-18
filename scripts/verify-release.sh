#!/usr/bin/env bash
# Usage: verify-release.sh vX.Y.Z [asset-directory] | image:version
# The local directory replaces only the download. Always query the registry.
set -euo pipefail
export LC_ALL=C
repo="${SURCH_REPO:-rhanka/surch}"
image="${SURCH_IMAGE:-ghcr.io/${repo%%/*}/surch}"
key="${SURCH_PUBKEY:-$(cd "$(dirname "$0")/.." && pwd)/surch.pub}"
stage=arguments
trap 'rc=$?; if (( rc != 0 )); then echo "FAIL — $stage" >&2; fi' EXIT
step() { stage=$*; printf '\n==> %s\n' "$stage"; }
require() {
  for tool in "$@"; do
    command -v "$tool" >/dev/null || { echo "Missing $tool" >&2; exit 3; }
  done
}

# CI-only modes still check the complete signed inventory and the live
# commit tag. Only --candidate reads signatures from a loopback registry.
mode=published
case ${1:-} in
  --candidate|--commit)
    mode=${1#--}
    shift
    [[ $# == 2 && $1 == v* && ${GITHUB_SHA:-} =~ ^[0-9a-f]{40}$ ]] || exit 2
    ;;
esac
tag=${1:-}
full=true
if [[ $tag == */*:* ]]; then
  full=false
  image=${tag%:*}
  tag=v${tag##*:}
  [[ $# == 1 ]] || exit 2
fi
if [[ $# -gt 2 || ! $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[a-zA-Z0-9_.-]+)?$ ]]; then
  echo "Usage: $0 vX.Y.Z [asset-directory] | image:version" >&2
  exit 2
fi
require docker jq cosign
version="$image:${tag#v}"
if $full; then
  require minisign sha256sum tar xz cmp sort realpath awk grep
  step "Inventory for $repo $tag"
  if [[ ! -s $key ]] || grep -q PLACEHOLDER "$key"; then
    echo "Supply a trusted minisign public key" >&2
    exit 1
  fi
  key=$(realpath "$key")
  manifest=release-manifest.json
  sbom="surch-sbom-$tag.cdx.json"
  archives=(surch-api-{x86_64-unknown-linux-gnu,x86_64-unknown-linux-musl,aarch64-unknown-linux-gnu,x86_64-apple-darwin,aarch64-apple-darwin}.tar.xz)
  covered=("$manifest" surch.pub "$sbom" "${archives[@]}" "${archives[@]/%/.minisig}")
  assets=("${covered[@]}" SHA256SUMS SHA256SUMS.minisig)
  if [[ $# == 2 ]]; then
    dir=$2
  else
    require curl
    dir=$(mktemp -d "${SURCH_WORKDIR:-$PWD}/surch-$tag.XXXXXXXX")
    echo "Downloading assets to $dir"
    for asset in "${assets[@]}"; do
      curl -fsSL --retry 3 "https://github.com/$repo/releases/download/$tag/$asset" -o "$dir/$asset"
    done
  fi
  cd "$dir"
  for asset in "${assets[@]}"; do
    [[ -s $asset && -f $asset && ! -L $asset ]] || { echo "Missing or invalid $asset" >&2; exit 1; }
  done
  shopt -s nullglob
  found=(*.tar.xz *.zip)
  [[ ${#found[@]} == ${#archives[@]} ]] || { echo "Unexpected archive" >&2; exit 1; }
  cmp "$key" surch.pub

  step "Signed SHA256SUMS and complete checksum coverage"
  minisign -Vm SHA256SUMS -p "$key"
  # Calculate over our fixed inventory. Never follow paths from a release.
  expected=$(sha256sum "${covered[@]}" | sort)
  actual=$(sort SHA256SUMS)
  [[ $actual == "$expected" ]]

  step "Minisign and archive contents"
  for archive in "${archives[@]}"; do
    echo "$archive"
    minisign -Vm "$archive" -p "$key"
    prefix=${archive%.tar.xz}
    files=$(tar -tJf "$archive" | sort)
    [[ $files == "$(printf '%s\n' "$prefix"/{surch-api,LICENSE,README.md} | sort)" ]]
    # Reject links, empty files and non-executable server binaries without extracting.
    tar -tvJf "$archive" | awk '
      $1 !~ /^-/ || $3 <= 0 || ($NF ~ /\/surch-api$/ && $1 !~ /^-..x/) { exit 1 }
    '
  done

  step "CycloneDX SBOM $sbom"
  jq -es 'length == 1 and (.[0] | .bomFormat == "CycloneDX"
    and (.specVersion | test("^1\\.[0-9]+$"))
    and (.components | type == "array" and length > 0))' "$sbom" >/dev/null

  step "Release manifest for $version"
  digest=$(jq -ers --arg tag "$tag" --arg image "$image" '
    select(length == 1) | .[0] |
    select(keys == ["commit","digest","image","tag"] and .tag == $tag and .image == $image
      and (.commit | test("^[0-9a-f]{40}$")) and (.digest | test("^sha256:[0-9a-f]{64}$"))) |
    .digest' "$manifest")
  echo "Manifest digest $digest"
else
  echo "Image-only mode. Archive and release manifest checks omitted."
fi

if [[ $mode != published ]]; then
  [[ $(jq -er .commit "$manifest") == "$GITHUB_SHA" ]]
  version="$image:sha-$GITHUB_SHA"
fi
step "Registry image digest for $version"
published=$(docker buildx imagetools inspect --format '{{json .Manifest}}' "$version" |
  jq -er '.digest | select(test("^sha256:[0-9a-f]{64}$"))')
echo "Registry digest $published"
[[ $published =~ ^sha256:[0-9a-f]{64}$ ]]
if $full; then [[ $digest == "$published" ]]; fi
ref="$image@$published"
identity=(--certificate-identity "https://github.com/$repo/.github/workflows/release.yml@refs/tags/$tag"
          --certificate-oidc-issuer https://token.actions.githubusercontent.com)
if [[ $mode == candidate ]]; then
  export COSIGN_REPOSITORY=localhost:5500/surch
  identity=(--key "$RUNNER_TEMP/candidate.pub" --insecure-ignore-tlog=true)
else
  unset COSIGN_REPOSITORY
fi
step "Cosign signature on $ref"
cosign verify "${identity[@]}" "$ref" >/dev/null
step "Cosign CycloneDX attestation on $ref"
bom=()
if $full; then bom=(--slurpfile release "$sbom"); fi
cosign verify-attestation --type cyclonedx "${identity[@]}" "$ref" |
  jq -es --arg hash "${published#sha256:}" "${bom[@]}" '
    any(.[] | .payload | @base64d | fromjson;
      any(.subject[]; .digest.sha256 == $hash) and
      .predicate.bomFormat == "CycloneDX" and
      ($ARGS.named.release == null or .predicate == $ARGS.named.release[0]))' >/dev/null
echo "PASS — $mode $tag $ref"
