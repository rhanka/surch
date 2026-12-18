# Recover the matchID deces service and roll back a release

Use this drill on the frozen candidate before cutover. The five-minute
budget starts at the rollback decision and ends at a verified backend
query. Keep a working previous service ready to route to. Restoring 28.9 M
records from object storage is a separate, timed recovery exercise.

## 1. Protect the previous release

1. Record both image digests, data volume IDs, routing configuration, old
   alias target, marker, corpus revision, exact live count and query results.
   Record and rehearse the deployment-specific route switch and restart commands.
   Stop writers, the monthly reload and snapshot retention. Keep them fenced
   throughout the drill. Check that the old backend can still serve searches.
2. On the previous Surch release, explicitly refresh the concrete index and
   marker (if present). Run step 2 with its physical index and a unique
   pre-upgrade snapshot name. A native Elasticsearch cluster needs its own
   ES backup and matching ES restore tools. The compatible HTTP surface
   does not make their repositories interchangeable.
3. **Before any new image writes**, take an independent, consistent volume
   copy using a stopped writer or a storage snapshot of the quiesced volume.
   Reopen a disposable clone with the old digest and full verification.
   Check the count, marker and queries. Retain the untouched copy and the
   old image with its own volume until acceptance. Never share a writable
   data directory. Abort if the independent copy cannot be verified.
4. Build the candidate offline on a different volume. Require zero failed
   bulk items. Use persistent builder and restore nodes with
   `SURCH_DATA_DIR` set and full verification (unset `SURCH_DATA_VERIFY`).
   Set `SURCH_ELASTIC_PRODUCT_COMPAT=1` on the service listening on port
   9200. Keep Redis available. Reserve room for both generations and
   staging. Check the previous route and backend restart procedure now.

### Capacity and retention

Budget disk as **old generation + new generation + temporary files**.
Measure allocated bytes on the restore filesystem, including spill files,
extra generations during a commit and any local repository copy. Staging
becomes the new index by rename, so count its final files once. Until a
rehearsal establishes the extra peak, reserve another full generation for
scratch. For example, with 80 GiB old and 90 GiB new, plan for
80 + 90 + 90 = **260 GiB**, or 180 GiB free alongside the old generation,
plus separate backup storage and operating headroom. Hard links can reduce
actual usage. Count other retained generations and concurrent restores
separately. With one 90 GiB generation retained every month, a year adds
1,080 GiB before backups.

For a logical restore, budget **serving RSS + compressed tarball + decoded
NDJSON + parsed document heap + private index build peak + overhead**.
Parsing and indexing overlap only in part, so this is a conservative sum
of measured components. Include source buffers, postings, allocator slack
and the reopened index in the rehearsal. For example, 8 GiB serving,
1 GiB compressed, 4 GiB NDJSON, 12 GiB parsed and 16 GiB building sum to
41 GiB. Adding 25% gives **51.25 GiB**. This example provides a planning
estimate. Actual matchID usage may exceed it. Measure peak RSS
and cgroup memory including file cache on a representative clone before
setting limits. Prefer segment restore for the full corpus.

After acceptance and the agreed rollback window, verify an independent
backup and confirm the superseded concrete name is absent from live aliases
and routes. Retire only that generation with an explicit index delete.
Verify absence after restart and record reclaimed bytes. Keep the protected
rollback copy for the agreed retention period.

## 2. Back up a frozen physical index

Use Bash, curl and jq. Set BUILD and DEST to distinct Surch base URLs,
SRC to a concrete index (the offline builder normally uses `deces`),
SNAP to a unique lowercase snapshot name and EXPECTED to the approved
count for this corpus (28,917,511 for the reference corpus). Use simple
lowercase letters, digits and hyphens in these names. Run this step again
for the candidate with its own values. Keep the reference outputs per run.

```bash
set -euo pipefail
: "${BUILD:?}" "${DEST:?}" "${SRC:?}" "${SNAP:?}" "${EXPECTED:?}"
TARGET="deces-$SNAP"
REPO=matchid
api() { curl -fsS -H 'Content-Type: application/json' "$@"; }
# Set BUCKET and REGION. Supply credentials to the server via its named client.
config=$(jq -nc --arg b "${BUCKET:?}" --arg r "${REGION:?}" \
  '{type:"s3",settings:{bucket:$b,region:$r,base_path:"surch/deces"}}')
# For fs instead, replace config with the following shared mount definition.
# config='{"type":"fs","settings":{"location":"/backup/surch/deces"}}'
register() {
  api -X PUT "$1/_snapshot/$REPO" -d "$(jq --argjson ro "$2" '.settings.readonly=$ro' <<<"$config")" |
    jq -e '.acknowledged == true'
}
check_count() {
  api "$1/$2/_count" | jq -e --argjson n "$EXPECTED" '.count == $n and .count > 0'
}
sample() {
  for query in '{"match":{"NOM":"DUPONT"}}' \
    '{"bool":{"must":[{"match":{"NOM":"BONNET"}},{"match":{"PRENOMS":"FRANCOIS"}}]}}'
  do
    api -X POST "$1/$2/_search" -d "{\"size\":10,\"track_total_hits\":true,\"query\":$query}" |
      jq -ec 'select(.timed_out != true and (._shards.failed // 0) == 0 and (.hits.hits|length)>0)
              | [.hits.total, [.hits.hits[]._id]]'
  done
}
api -X POST "$BUILD/$SRC/_refresh" | jq -e '._shards.failed == 0'
check_count "$BUILD" "$SRC"
sample "$BUILD" "$SRC" > "$SNAP.expected"
register "$BUILD" false
api -X POST "$BUILD/_snapshot/$REPO/_verify" | jq -e '(.nodes|length)>0'
api -X PUT "$BUILD/_snapshot/$REPO/$SNAP?wait_for_completion=true" \
  -d "{\"indices\":\"$SRC\",\"include_global_state\":false}" |
  tee "$SNAP.create.json" | jq -e --arg src "$SRC" \
  '.snapshot | .state=="SUCCESS" and .indices==[$src] and .surch.format=="segments-v2"'
```

Only one writer may use a repository. Consult [snapshot settings](snapshot-v2.md)
for custom endpoints and clients. Registration is in memory. Repeat it after
restart. Preserve the entire prefix including shared blobs and `index-0`.
New snapshots store BLAKE3 checksums of the JSON metadata and logical
tarballs in `index-0`. Protect this root manifest against changes. For
logical restores, set `"require_payload_digest":true` in the restore body
to reject archives without a payload digest. By default a legacy entry
without that digest emits a warning and still checks gzip integrity,
source index, document count and alias definitions before publication.
A sealed entry with a missing or incorrect digest always fails. Alias
checks also run when `include_aliases` is false. Restores use the snapshot's
resolved definitions without applying destination templates. Segment
restores always check blob hashes and the live count. Rehearse a restore
before relying on a copy.

A new snapshot raises repository `min_version` to 2, including on an
existing repository. Use a separate writable prefix per release. Older
binaries that ignore the gate can strip seals when rewriting the root.
Use storage-level versioning or immutable copies of the whole repository,
including `index-0`. The root is the trust anchor and is not authenticated
by its own checksums. On filesystem repositories each object syncs its
ancestor directories through the repository root. Measure this cost on the
target mount. Directory sync returning EINVAL emits a warning and weakens
power-loss guarantees. Use a mount with working directory fsync for the
durable drill. Other sync errors fail the operation.

## 3. Restore under a fresh name and verify

Run on an isolated candidate with a previous `deces` alias or no alias.
Require a 404 on the unused target. Keep snapshot aliases disabled so
validation cannot switch live traffic. Start the restore timer here.

```bash
register "$DEST" true
api "$DEST/_snapshot/$REPO/$SNAP" | jq -e --arg src "$SRC" \
  '.snapshots[0] | .state=="SUCCESS" and .indices==[$src]'
test "$(curl -sS -o /dev/null -w '%{http_code}' "$DEST/$TARGET/_count")" = 404
body=$(jq -nc --arg src "$SRC" --arg dst "$TARGET" \
  '{indices:$src,ignore_unavailable:false,include_global_state:false,include_aliases:false,
    rename_pattern:("^"+$src+"$"),rename_replacement:$dst,index_settings:{"index.number_of_replicas":0}}')
restore_start=$SECONDS
api -X POST "$DEST/_snapshot/$REPO/$SNAP/_restore?wait_for_completion=true" -d "$body" |
  jq -e --arg dst "$TARGET" '.snapshot | .indices==[$dst] and .shards.failed==0 and .shards.successful==1'
verify() {
  api "$1/_cluster/health/$2?wait_for_status=green&timeout=60s" |
    jq -e '.status=="green" and .timed_out != true'
  check_count "$1" "$2"
  sample "$1" "$2" > "$SNAP.observed"
  diff -u "$SNAP.expected" "$SNAP.observed"
}
verify "$DEST" "$TARGET"
echo "Restore through sample verification took $((SECONDS-restore_start)) s"
```

Stop on any error. Check the previous alias and marker. After interruption
restart on the same volume to sweep staging. Retry if the target is absent.
A lost response after publication can leave a complete target. Verify its
identity, count and queries before reuse. If uncertain, quarantine it and
use a new name. On checksum errors replace the damaged repository from a
verified independent copy. Never edit hashes or force a partial restore.

Publication is atomic per index. A later failure in a multi-index request
leaves earlier successes in place. Inventory them before retrying. With
`wait_for_completion=false`, poll the Surch extension
`GET /_snapshot/{repository}/{snapshot}/_restore/_status` for the latest
accepted background attempt. Check its ID, indices and state
(`IN_PROGRESS`, `SUCCESS`, or `FAILED` with a reason). Only the last 64
accepted attempts across this process are retained. A restart or eviction
can yield 404. Preserve logs and verify the concrete targets independently.
Avoid overlapping attempts for the same name. The legacy raw import
route rejects duplicate IDs and can return 400 even for a storage failure.
Check space and server logs before diagnosing an invalid archive.

On a persistent node, restore and index removal journal their targets in
`PENDING`. The atomic `ALIASES` replacement commits the operation ID, even
for restore without aliases. Reopen with the same or a compatible build
to discard uncommitted restores and finish committed deletions. Never
remove the journal manually. A catalog recovery error can fence durable
writes until restart. Repair storage first and check the alias and concrete
names after reopening. Unknown index sidecars are retained for inspection.

## 4. Publish and restart

Confirm that `deces` is an alias with one recorded old target, or absent
on a fresh volume. Stop if it is a concrete index. Set OLD to that target
or leave it empty for first installation. Use one alias request and preserve
the previous generation. Update the marker only after checking the alias.

```bash
if [[ -n ${OLD:-} ]]; then
  api "$DEST/_alias/deces" | jq -e --arg old "$OLD" 'keys==[$old]'
else
  test "$(curl -sS -o /dev/null -w '%{http_code}' "$DEST/deces/_count")" = 404
fi
swap=$(jq -nc --arg old "${OLD:-}" --arg dst "$TARGET" \
  '{actions:((if $old=="" then [] else [{remove:{index:$old,alias:"deces"}}] end)
             + [{add:{index:$dst,alias:"deces"}}])}')
api -X POST "$DEST/_aliases" -d "$swap" | jq -e '.acknowledged == true'
api "$DEST/_alias/deces" | jq -e --arg dst "$TARGET" 'keys==[$dst]'
verify "$DEST" deces
marker=.matchid-restore-state
api -X PUT "$DEST/$marker/_doc/deces" \
  -d "$(jq -nc --arg s "$SNAP" '{snapshot_name:$s,updated_at:(now|todateiso8601)}')" |
  jq -e '.result=="created" or .result=="updated"'
api -X POST "$DEST/$marker/_refresh" | jq -e '._shards.failed==0'
```

Restart the candidate on its own volume and time up to the first verified
query. Repeat the checks below after changing the service route. Alias
and marker are separate commits. On disagreement pause automation, verify
the actual alias and generation, then repair and refresh the marker.

```bash
api "$DEST/_alias/deces" | jq -e --arg dst "$TARGET" 'keys==[$dst]'
api "$DEST/$marker/_doc/deces" | jq -e --arg s "$SNAP" '._source.snapshot_name==$s'
verify "$DEST" deces
api "$DEST/_prometheus_metrics" | grep 'surch_search_total'
```

Switch the service behind `http://elasticsearch:9200` in the backend
network. Keep one owner of that address. Restart deces-backend, check Redis
and replay the frozen matchID requests through the backend. Verify the
product header from that network. The [swap guide](../wp-d-matchid/swap-guide.md)
contains conflicting routing and metrics instructions. Changing ELASTIC_URL
alone cannot switch the hardcoded address. Scrape `/_prometheus_metrics`
on the Surch API listener. Keep ES hot for at least seven days.

```bash
LIVE=http://elasticsearch:9200
curl -fsS -D - -o /dev/null "$LIVE/" | grep -i '^x-elastic-product: Elasticsearch'
verify "$LIVE" deces
```

## 5. Roll back within five minutes

- **0–1 min** — Start the incident clock on any mismatch, timeout, failed
  health check or elevated error rate. Freeze reloads and writes. Preserve
  logs and the candidate volume. Confirm the previous warm endpoint.
  Record `rollback_start=$SECONDS` in the operator shell. Use the switch
  and restart commands recorded for the deployed service in step 1.
- **1–3 min** — Route `elasticsearch:9200` back to the warm ES service or
  the previous Surch digest with its matching volume. Restart deces-backend
  and check Redis. Use the deployment's rehearsed service switch. Never
  point the previous binary at the upgraded volume unless it supports all
  committed formats. Require support for META 5, ALIA 2 and pending
  catalog recovery on any volume written by this build.
  Otherwise use the retained old volume or restore the pre-upgrade snapshot
  with its matching build onto a clean volume before routing to it.
- **3–5 min** — From the backend network check the old count, health,
  saved top IDs, alias and marker where applicable. Use the previous
  EXPECTED and SNAP with `verify http://elasticsearch:9200 deces` for
  Surch. For ES compare against its own saved baseline. Confirm a real
  backend query, record elapsed seconds and error rates. Escalate a miss
  immediately. A cold restore cannot be assumed to meet this budget.

Run these Surch checks from the backend network after routing back.
Use the previous baseline files and values saved in step 1. For the
original ES service, use the same count and sample checks against its
baseline and omit the Surch marker check.

```bash
LIVE=http://elasticsearch:9200
EXPECTED=${PREVIOUS_COUNT:?}
SNAP=${PREVIOUS_SNAPSHOT:?}
verify "$LIVE" deces
api "$LIVE/_alias/deces" | jq -e --arg old "${PREVIOUS_INDEX:?}" 'keys==[$old]'
api "$LIVE/.matchid-restore-state/_doc/deces" |
  jq -e --arg s "${PREVIOUS_MARKER:?}" '._source.snapshot_name==$s'
```

Immediately after the backend replay succeeds, record
`elapsed=$((SECONDS-rollback_start))` and gate with `test "$elapsed" -le 300`.
Use the same shell for both timestamps. Record the first correct response
separately from the end of the full sample comparison.

## Evidence still required on the matchID VM

For each frozen digest record the corpus ID, exact counts, resource limits
and VM configuration. Measure total S3 prefix size and incremental bytes,
restore request to first correct query, restart to first correct query,
and decision to verified rollback (≤300 s). Compare ingest at 30 concurrent
requests of 500 records against ES at equal resources, including explicit
refresh, elapsed time, documents/s, exact counts and zero item failures.
Require throughput at least equal to ES. Retain raw timings, p50/p95/p99/max
query latency, peak and final RSS, replay verdicts and a human-readable
report. These full-scale measurements are pending.
