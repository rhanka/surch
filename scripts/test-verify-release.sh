#!/usr/bin/env bash
# Real archives, hashes and JSON. Only remote trust and registry calls are doubles.
set -euo pipefail
root=$PWD
work=$(mktemp -d "${TMPDIR:-$root}/.verify-test.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
cd "$work"
mkdir bin good
export PATH="$work/bin:$PATH" SURCH_PUBKEY="$work/trusted.pub" SURCH_REPO=rhanka/surch
export fixture_digest="sha256:$(printf 'a%.0s' {1..64})"
export fixture_bom='{"bomFormat":"CycloneDX","specVersion":"1.5","components":[{"name":"test"}]}'
echo fixture > trusted.pub
cp trusted.pub good/surch.pub
echo "$fixture_bom" > good/surch-sbom-v1.2.3.cdx.json
jq -n --arg digest "$fixture_digest" '{tag:"v1.2.3",commit:("b"*40),image:"ghcr.io/rhanka/surch",digest:$digest}' > good/release-manifest.json
for target in x86_64-unknown-linux-{gnu,musl} aarch64-unknown-linux-gnu {x86_64,aarch64}-apple-darwin; do
  dir=surch-api-$target
  mkdir "$dir"
  for name in surch-api LICENSE README.md; do echo fixture > "$dir/$name"; done
  chmod +x "$dir/surch-api"
  tar -cJf "good/$dir.tar.xz" "$dir"/{surch-api,LICENSE,README.md}
  echo valid > "good/$dir.tar.xz.minisig"
done
hashes() {
  (cd "$1" && sha256sum release-manifest.json surch.pub surch-sbom-*.cdx.json *.tar.xz *.tar.xz.minisig > SHA256SUMS)
}
hashes good
echo valid > good/SHA256SUMS.minisig

cat > bin/minisign <<'SH'
#!/usr/bin/env bash
[[ $1 == -Vm && $3 == -p && $4 == "$SURCH_PUBKEY" && $(cat "$2.minisig") == valid ]]
SH
cat > bin/docker <<'SH'
#!/usr/bin/env bash
[[ $* == "buildx imagetools inspect --format {{json .Manifest}} ghcr.io/rhanka/surch:${expected_tag:-1.2.3}" ]] || exit 1
# BuildKit can attach provenance even with only one runnable platform.
jq -n --arg digest "${published:-$fixture_digest}" --arg child "${amd64_child:-}" '
  if $child == "" then
    {mediaType:"application/vnd.oci.image.manifest.v1+json", digest:$digest}
  else
    {mediaType:"application/vnd.oci.image.index.v1+json", digest:$digest, manifests:[
      {digest:$child, platform:{os:"linux",architecture:"amd64"}},
      {digest:("sha256:" + ("e"*64)), platform:{os:"unknown",architecture:"unknown"}}
    ]}
  end'
SH
cat > bin/cosign <<'SH'
#!/usr/bin/env bash
set -eu
[[ ${!#} == "ghcr.io/rhanka/surch@$fixture_digest" ]]
if [[ ${COSIGN_REPOSITORY:-} == localhost:5500/surch ]]; then
  [[ $* == *"--key $RUNNER_TEMP/candidate.pub --insecure-ignore-tlog=true"* ]]
else
  [[ $* == *"--certificate-identity https://github.com/rhanka/surch/.github/workflows/release.yml@refs/tags/v1.2.3 "* ]]
fi
[[ $1 != "${reject:-}" ]]
if [[ $1 == verify-attestation ]]; then
  [[ $* == *"--type cyclonedx"* ]]
  jq -n --argjson bom "${predicate:-$fixture_bom}" --arg hash "${fixture_digest#sha256:}" \
    '{payload:({subject:[{digest:{sha256:$hash}}],predicate:$bom}|tojson|@base64)}'
else
  [[ $1 == verify ]]
fi
SH
cat > bin/curl <<'SH'
#!/usr/bin/env bash
set -eu
[[ $4 == https://github.com/rhanka/surch/releases/download/v1.2.3/* && $5 == -o ]]
cp "good/${4##*/}" "$6"
SH
chmod +x bin/*
verify() { "$root/scripts/verify-release.sh" v1.2.3 "$1"; }
export GITHUB_SHA=$(printf 'b%.0s' {1..40}) IMAGE=ghcr.io/rhanka/surch
jq 'del(.tag)' good/release-manifest.json > candidate.json
candidate() { expected_tag="sha-$GITHUB_SHA" "$root/scripts/check-release-candidate.sh" candidate.json; }
candidate
if published="sha256:$(printf 'c%.0s' {1..64})" candidate; then exit 1; fi
if GITHUB_SHA=$(printf 'd%.0s' {1..40}) candidate; then exit 1; fi
for mode in --candidate --commit; do
  RUNNER_TEMP=$work expected_tag="sha-$GITHUB_SHA" "$root/scripts/verify-release.sh" "$mode" v1.2.3 good
  if RUNNER_TEMP=$work expected_tag="sha-$GITHUB_SHA" reject=verify-attestation \
    "$root/scripts/verify-release.sh" "$mode" v1.2.3 good > transcript 2>&1; then exit 1; fi
done
verify good
# Both checks must use the index digest even when its only image is amd64.
(
  export amd64_child="sha256:$(printf 'd%.0s' {1..64})"
  candidate
  verify good
)
"$root/scripts/verify-release.sh" v1.2.3 > transcript
grep -q PASS transcript
"$root/scripts/verify-release.sh" ghcr.io/rhanka/surch:1.2.3 > transcript
grep -q PASS transcript
fails() {
  if verify bad > transcript 2>&1; then echo "Accepted $1" >&2; exit 1; fi
  grep -q FAIL transcript || { cat transcript; exit 1; }
  echo "Rejected $1"
  rm -rf bad
  cp -R good bad
}
cp -R good bad
archive=surch-api-$target.tar.xz
for file in "$archive" "$archive.minisig" release-manifest.json SHA256SUMS SHA256SUMS.minisig surch-sbom-v1.2.3.cdx.json surch.pub; do
  rm "bad/$file"
  fails "missing $file"
done
sed -i '1d' bad/SHA256SUMS
fails 'incomplete checksum coverage'
echo tamper >> "bad/$archive"
fails 'checksum mismatch'
echo forged > bad/SHA256SUMS.minisig
fails 'unsigned checksums'
echo forged > "bad/$archive.minisig"
hashes bad
fails 'forged archive'
tar -cJf "bad/$archive" "$dir"/{surch-api,LICENSE}
hashes bad
fails 'incomplete archive contents'
echo '{' > bad/surch-sbom-v1.2.3.cdx.json
hashes bad
fails 'malformed SBOM'
sed -i 's/v1.2.3/v1.2.4/' bad/release-manifest.json
hashes bad
fails 'wrong release'
published="sha256:$(printf 'c%.0s' {1..64})" fails 'different published digest'
amd64_child=$fixture_digest published="sha256:$(printf 'c%.0s' {1..64})" fails 'matching child under a different index'
reject=verify fails 'missing cosign signature'
reject=verify-attestation fails 'missing attestation'
predicate='{"bomFormat":"CycloneDX"}' fails 'different attested SBOM'

echo unexpected > bad/extra.tar.xz
fails 'unverified archive'
