#!/usr/bin/env bash
# vm-surch-ci.sh — MVP surch-ci campaign on one engine-bench VM
# (docs/ops/surch-ci-campaign.md): 29.3 M deces documents, Elasticsearch
# 8.6.1 then Surch, each under the SAME caps (1 core, 4.5 GiB including page
# cache), measured by fair-ab.sh, then:
#   - deces-backend load replay (scripts/bench/deces-backend-load.ts) on the
#     index fair-ab.sh keeps alive during HOLD_SECONDS: latency per
#     deces-backend form and bulk-link rows/s;
#   - Surch only, when S3 is configured: snapshot to S3, then restore into a
#     fresh container under the same caps (restore time, first query time,
#     artefact size).
# Writes $OUT/summary.md (both engines side by side) and keeps every raw
# report next to it.
#
# Required env:
#   CORPUS        deces bulk NDJSON (action/doc lines), decompressed
#   SURCH_IMAGE   ghcr.io/rhanka/surch:sha-<full 40-char sha> (docker-build.yml dispatch,
#                 long-format tag; pin by digest for a campaign)
#   MATCHID_SRC   matchID checkout (public repo), for deces-backend buildRequest
# Optional env:
#   MAPPING (tests/matchid_compat/deces/mapping_real.json), OUT ($HOME/surch-ci-out),
#   CPUSET (0), MEM_LIMIT (4608m), SETS (50), ROUNDS (1), CONCURRENCY (4),
#   LINK_CONCURRENCY (2), ENGINES ("es surch"), HOLD (7201, unique sleep token)
#   S3_BUCKET, S3_ENDPOINT (s3.fr-par.scw.cloud), S3_REGION (fr-par), S3_BASE_PATH (surch-ci/<sha>),
#   S3_ENV_FILE  file with SURCH_S3_CLIENT_DEFAULT_ACCESS_KEY / _SECRET_KEY
#                (never passed on a command line; mode 600 expected)
# Exit: 0 when every step ran; non-zero on the first failed step.
set -euo pipefail
export LC_ALL=C

REPO=$(cd "$(dirname "$0")/../.." && pwd)
: "${CORPUS:?CORPUS must point to the decompressed deces bulk NDJSON}"
: "${SURCH_IMAGE:?SURCH_IMAGE must name the Surch image under test}"
: "${MATCHID_SRC:?MATCHID_SRC must point to a matchID checkout}"
MAPPING=${MAPPING:-$REPO/tests/matchid_compat/deces/mapping_real.json}
OUT=${OUT:-$HOME/surch-ci-out}
CPUSET=${CPUSET:-0}
MEM_LIMIT=${MEM_LIMIT:-4608m}
SETS=${SETS:-50}
ROUNDS=${ROUNDS:-1}
CONCURRENCY=${CONCURRENCY:-4}
LINK_CONCURRENCY=${LINK_CONCURRENCY:-2}
ENGINES=${ENGINES:-es surch}
HOLD=${HOLD:-7201}
S3_BUCKET=${S3_BUCKET:-}
S3_ENDPOINT=${S3_ENDPOINT:-}
S3_REGION=${S3_REGION:-fr-par}
S3_ENV_FILE=${S3_ENV_FILE:-}
INDEX=deces_bench
NET=fair-ab-net
SHA=$(printf '%s' "$SURCH_IMAGE" | sed -n 's/.*sha-\([0-9a-f]\{7\}\).*/\1/p')
S3_BASE_PATH=${S3_BASE_PATH:-surch-ci/${SHA:-unknown}}

log() { printf '[vm-surch-ci %s] %s\n' "$(date -u +%H:%M:%S)" "$*" >&2; }
die() { log "FAIL: $*"; exit 1; }
now_ms() { date +%s%3N; }

# ---- preflight ---------------------------------------------------------------
for tool in docker jq curl node tsx; do command -v "$tool" >/dev/null || die "missing tool: $tool"; done
[ -s "$CORPUS" ] || die "CORPUS not found: $CORPUS"
[ -s "$MAPPING" ] || die "MAPPING not found: $MAPPING"
[ -f "$MATCHID_SRC/packages/deces-backend/src/buildRequest.ts" ] || die "no deces-backend in $MATCHID_SRC"
S3_ON=0
if [ -n "$S3_BUCKET" ]; then
  [ -n "$S3_ENDPOINT" ] && [ -s "$S3_ENV_FILE" ] || die "S3_BUCKET set but S3_ENDPOINT or S3_ENV_FILE missing"
  S3_ON=1
fi
mkdir -p "$OUT"
log "image $SURCH_IMAGE, cpuset $CPUSET, mem $MEM_LIMIT, engines [$ENGINES], S3 $([ $S3_ON = 1 ] && echo on || echo off)"

# Surch container env: data directory on the measured volume (fair-ab mounts
# it at /tmp) + S3 credentials. Built in $OUT with mode 600, removed on exit.
SURCH_ENV="$OUT/.surch.env"
umask 077
{
  echo "SURCH_DATA_DIR=/tmp/data"
  # Same read path for the indexing container (fair-ab also passes these)
  # and the restored one: without them a restored index rebuilt its
  # postings in RAM on the next materialize, so the restore measure was
  # not the configuration under test.
  echo "SURCH_POSTINGS_DISK=1"
  echo "SURCH_SOURCE_COMPRESS=1"
  if [ $S3_ON = 1 ]; then cat "$S3_ENV_FILE"; fi
} > "$SURCH_ENV"
umask 022
cleanup() {
  rm -f "$SURCH_ENV"
  docker rm -f fairab-restore >/dev/null 2>&1 || true
  docker volume rm fairab-vol-restore >/dev/null 2>&1 || true
  docker network rm "$NET" >/dev/null 2>&1 || true
}
trap cleanup EXIT

# ---- load corpus ---------------------------------------------------------------
LOAD="$OUT/load-corpus.json"
if [ ! -s "$LOAD" ]; then
  log "generating load corpus ($SETS sets) from $CORPUS"
  MATCHID_BACKEND_SRC="$MATCHID_SRC/packages/deces-backend/src" NODE_PATH="$REPO/scripts/matchid/stubs" SETS="$SETS" \
    tsx "$REPO/scripts/matchid/gen-deces-backend-load.ts" "$CORPUS" > "$LOAD"
fi

engine_ip() { docker inspect -f "{{(index .NetworkSettings.Networks \"$NET\").IPAddress}}" "$1"; }

s3_repo_body() {
  jq -nc --arg b "$S3_BUCKET" --arg e "$S3_ENDPOINT" --arg r "$S3_REGION" --arg p "$S3_BASE_PATH" --argjson ro "$1" \
    '{type:"s3",settings:{bucket:$b,endpoint:$e,region:$r,base_path:$p,readonly:$ro}}'
}

# ---- one engine: fair-ab measurements, then load replay during the hold --------
run_engine() {
  local engine=$1 fab_log="$OUT/fair-ab-$1.log"
  log "$engine: fair-ab.sh (indexing, disk, memory, probes)"
  # Build memory budgets of the July 28.9 M runs that held 4 GiB
  # (vm-l2-ovh.sh): without them Surch keeps the whole index build in
  # anonymous memory and thrashes at the cap (surch-ci 2026-12-05, VM 2:
  # anon 4587 MiB / 4608, memory.events max 1.3 M, PSI full 24 %).
  ENGINES=$engine CPUSET=$CPUSET MEM_LIMIT=$MEM_LIMIT BULK_FILE=$CORPUS MAPPING_FILE=$MAPPING \
    PROBE_FIELD_NOM=NOM PROBE_FIELD_PRENOMS=PRENOMS POSTINGS_DISK=1 SURCH_SOURCE_COMPRESS=1 \
    SURCH_FLUSH_BUDGET_BYTES=${SURCH_FLUSH_BUDGET_BYTES:-268435456} \
    SURCH_MERGE_FANIN=${SURCH_MERGE_FANIN:-8} \
    SURCH_DENSIFY_BUDGET_DOCS=${SURCH_DENSIFY_BUDGET_DOCS:-1000000} \
    SURCH_MERGE_MAX_DOCS=${SURCH_MERGE_MAX_DOCS:-7000000} \
    SURCH_IMAGE=$SURCH_IMAGE SURCH_ENV_FILE=$SURCH_ENV HOLD_SECONDS=$HOLD OUT_DIR="$OUT/fair-ab" \
    "$REPO/deploy/bench-local/fair-ab.sh" > "$fab_log" 2>&1 &
  local fab=$!
  until grep -q "HOLD_SECONDS=$HOLD" "$fab_log" 2>/dev/null; do
    kill -0 "$fab" 2>/dev/null || { wait "$fab" || true; die "$engine: fair-ab.sh ended before its hold (see $fab_log)"; }
    sleep 10
  done
  local ip; ip=$(engine_ip "fairab-$engine")
  local url="http://$ip:9200"
  log "$engine: load replay on $url"
  tsx "$REPO/scripts/bench/deces-backend-load.ts" --url "$url" --replay "$LOAD" --index "$INDEX" \
    --out "$OUT/load-$engine.json" --concurrency "$CONCURRENCY" --link-concurrency "$LINK_CONCURRENCY" \
    --rounds "$ROUNDS" || log "$engine: load replay reported errors (kept in load-$engine.json)"

  if [ "$engine" = surch ] && [ $S3_ON = 1 ]; then
    log "surch: snapshot to s3://$S3_BUCKET/$S3_BASE_PATH"
    curl -fsS -XPUT "$url/_snapshot/surchci" -H 'content-type: application/json' -d "$(s3_repo_body false)" > /dev/null
    local t0; t0=$(now_ms)
    curl -fsS -XPUT "$url/_snapshot/surchci/snap?wait_for_completion=true" -H 'content-type: application/json' \
      -d "{\"indices\":\"$INDEX\",\"include_global_state\":false}" > "$OUT/snapshot.json"
    echo "{\"snapshot_ms\":$(( $(now_ms) - t0 ))}" > "$OUT/snapshot-timing.json"
  fi

  # End the hold: fair-ab.sh sleeps "$HOLD" seconds, then tears down.
  pkill -f "^sleep $HOLD\$" || true
  wait "$fab" || log "$engine: fair-ab.sh exit status non-zero (see $fab_log)"
}

restore_surch() {
  log "surch: restore into a fresh container under the same caps"
  docker network create "$NET" > /dev/null 2>&1 || true
  docker volume create fairab-vol-restore > /dev/null
  docker run -d --name fairab-restore --network "$NET" --cpuset-cpus="$CPUSET" \
    --memory="$MEM_LIMIT" --memory-swap="$MEM_LIMIT" -v fairab-vol-restore:/tmp \
    -e SURCH_PORT=9200 -e SURCH_ELASTIC_PRODUCT_COMPAT=1 --env-file "$SURCH_ENV" "$SURCH_IMAGE" > /dev/null
  local ip; ip=$(engine_ip fairab-restore)
  local url="http://$ip:9200" i
  for i in $(seq 1 120); do curl -fsS "$url/" > /dev/null 2>&1 && break; sleep 1; done
  curl -fsS -XPUT "$url/_snapshot/surchci" -H 'content-type: application/json' -d "$(s3_repo_body true)" > /dev/null
  local body="{\"indices\":\"$INDEX\",\"include_global_state\":false,\"rename_pattern\":\"^$INDEX\$\",\"rename_replacement\":\"${INDEX}_restored\",\"index_settings\":{\"index.number_of_replicas\":0}}"
  local t0; t0=$(now_ms)
  curl -fsS -XPOST "$url/_snapshot/surchci/snap/_restore?wait_for_completion=true" -H 'content-type: application/json' \
    -d "$body" > "$OUT/restore.json"
  local restore_ms=$(( $(now_ms) - t0 ))
  curl -fsS -XPOST "$url/${INDEX}_restored/_search" -H 'content-type: application/json' \
    -d '{"query":{"match":{"NOM":"MARTIN"}},"size":1}' > /dev/null
  local first_query_ms=$(( $(now_ms) - t0 ))
  local count; count=$(curl -fsS "$url/${INDEX}_restored/_count" | jq '.count')
  local peak; peak=$(docker exec fairab-restore cat /sys/fs/cgroup/memory.peak 2>/dev/null || echo null)
  local data_bytes; data_bytes=$(docker run --rm -v fairab-vol-restore:/d alpine:3 du -sb /d/data 2>/dev/null | cut -f1 || echo null)
  jq -n --argjson r "$restore_ms" --argjson f "$first_query_ms" --argjson c "${count:-null}" \
    --argjson p "${peak:-null}" --argjson d "${data_bytes:-null}" \
    '{restore_ms:$r, restore_to_first_query_ms:$f, restored_count:$c, memory_peak_bytes:$p, restored_data_dir_bytes:$d}' \
    > "$OUT/restore-timing.json"
  tsx "$REPO/scripts/bench/deces-backend-load.ts" --url "$url" --replay "$LOAD" --index "${INDEX}_restored" \
    --out "$OUT/load-surch-restored.json" --concurrency "$CONCURRENCY" --link-concurrency "$LINK_CONCURRENCY" \
    --rounds 1 || log "surch restored: load replay reported errors"
}

for engine in $ENGINES; do run_engine "$engine"; done
case " $ENGINES " in
  *" surch "*) if [ $S3_ON = 1 ]; then restore_surch; fi ;;
esac

# ---- summary ---------------------------------------------------------------------
fab() { jq -r "$2 | if . == null then \"n/a\" else . end" "$OUT/fair-ab/$1.json" 2>/dev/null || echo n/a; }
ld() { jq -r "$2 | if . == null then \"n/a\" else . end" "$OUT/load-$1.json" 2>/dev/null || echo n/a; }
{
  echo "# surch-ci $(hostname) — $SURCH_IMAGE"
  echo
  echo "Caps: cpuset \`$CPUSET\`, memory \`$MEM_LIMIT\` (page cache included). Corpus: \`$(basename "$CORPUS")\`."
  echo "Load corpus: $SETS sets of the deces-backend forms, $ROUNDS measured round(s), concurrency $CONCURRENCY (search) / $LINK_CONCURRENCY (link)."
  echo
  echo "| Measure | ES 8.6.1 | Surch |"
  echo "|---|---|---|"
  for row in "indexed docs|.count" "survived index|.survived_index" "index docs/s|.index_doc_s" \
             "disk MiB|.disk_mib" "RSS container|.rss_container" "anon bytes (warm)|.mem_anon_bytes_warm" \
             "file cache bytes (warm)|.mem_file_bytes_warm"; do
    echo "| ${row%%|*} | $(fab es "${row#*|}") | $(fab surch "${row#*|}") |"
  done
  for row in "search p50 ms|.search.all.p50_ms" "search p95 ms|.search.all.p95_ms" "search p99 ms|.search.all.p99_ms" \
             "search errors|.search.all.errors" "link rows/s|.link.rows_per_s" "link chunk p95 ms|.link.all.p95_ms" \
             "link errors|.link.all.errors"; do
    echo "| ${row%%|*} | $(ld es "${row#*|}") | $(ld surch "${row#*|}") |"
  done
  echo
  echo "## Search p95 per deces-backend form (ms)"
  echo
  echo "| Form | ES 8.6.1 | Surch |"
  echo "|---|---|---|"
  for f in $(jq -r '.search.forms | keys[]' "$OUT/load-surch.json" "$OUT/load-es.json" 2>/dev/null | sort -u); do
    echo "| $f | $(ld es ".search.forms[\"$f\"].p95_ms") | $(ld surch ".search.forms[\"$f\"].p95_ms") |"
  done
  if [ -s "$OUT/restore-timing.json" ]; then
    echo
    echo "## Surch snapshot / restore (S3)"
    echo
    echo '```json'
    jq -s 'add' "$OUT/snapshot-timing.json" "$OUT/restore-timing.json"
    echo '```'
  fi
} > "$OUT/summary.md"
log "done: $OUT/summary.md"
