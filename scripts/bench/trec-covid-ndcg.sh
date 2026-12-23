#!/usr/bin/env bash
# TREC-COVID BEIR NDCG@10 + Recall@10 parity test against a BM25-only engine.
# Usage: trec-covid-ndcg.sh <label> <out_file> <url>
#
# Indexes TREC-COVID corpus (171 k docs), runs all 50 test queries, computes
# NDCG@10 per query (graded relevance 0/1/2 -> 2^rel - 1) and Recall@10,
# averages, compares with Lucene/Anserini baseline 0.595.
#
# Idempotent: downloads the BEIR archive to target/beir/ the first time only.
set -euo pipefail

# Portability: the bench-driver image runs this on bash + busybox, with no GNU
# coreutils, no procps and no gawk.
# - sub-second timing comes from bash 5 $EPOCHREALTIME: busybox `date` has no
#   %N and prints a literal "%N" for `date +%s.%N`.
# - the report timestamp uses `date -u +...`: `date -Iseconds` needs a busybox
#   built with long options.
# - LC_ALL=C pins the '.' that bench_report parses out of bulk_ms and keeps
#   $EPOCHREALTIME on '.' whatever the host locale.
export LC_ALL=C

LABEL="${1:?label}"
OUT="${2:?out}"
URL="${3:?url}"
INDEX="trec-covid"
BEIR_ROOT="${BEIR_DIR:-/home/antoinefa/src/surch/target/beir}"
DATA="$BEIR_ROOT/trec-covid"
ARCHIVE_URL="https://public.ukp.informatik.tu-darmstadt.de/thakur/BEIR/datasets/trec-covid.zip"
ARCHIVE="$BEIR_ROOT/trec-covid.zip"
TMP=$(mktemp -d)
# Per-request curl timeout (B1): a slow/hung engine must abort the run
# (curl rc 28 via http_request) instead of hanging or being censored.
BENCH_HTTP_TIMEOUT="${BENCH_HTTP_TIMEOUT:-120}"
case "$BENCH_HTTP_TIMEOUT" in
  ''|*[!0-9]*|0) echo "[trec-covid-ndcg.sh] BENCH_HTTP_TIMEOUT must be a positive integer (got '$BENCH_HTTP_TIMEOUT')" >&2; exit 1 ;;
esac
TREC_COVID_BULK_CHUNK_SIZE="${TREC_COVID_BULK_CHUNK_SIZE:-8m}"
trap 'rm -rf "$TMP"' EXIT

SCRIPT_NAME="${0##*/}"

http_request() {
  local label="${1:?label}"
  local method="${2:?method}"
  local url="${3:?url}"
  shift 3

  local response_file
  response_file=$(mktemp "$TMP/http-response.XXXXXX")
  local status
  local curl_rc=0
  status=$(curl -sS --max-time "$BENCH_HTTP_TIMEOUT" -o "$response_file" -w '%{http_code}' -X "$method" "$@" "$url") || curl_rc=$?

  if [ "$curl_rc" -ne 0 ]; then
    echo "[$SCRIPT_NAME] curl failed during $label: $method $url (exit $curl_rc)" >&2
    if [ -s "$response_file" ]; then
      echo "[$SCRIPT_NAME] response body:" >&2
      sed -n '1,40p' "$response_file" >&2
    fi
    return "$curl_rc"
  fi

  if [ "$status" -lt 200 ] || [ "$status" -ge 300 ]; then
    echo "[$SCRIPT_NAME] HTTP $status during $label: $method $url" >&2
    if [ -s "$response_file" ]; then
      echo "[$SCRIPT_NAME] response body:" >&2
      sed -n '1,40p' "$response_file" >&2
    else
      echo "[$SCRIPT_NAME] response body: <empty>" >&2
    fi
    return 22
  fi

  cat "$response_file"
}

# -- Step 1: ensure dataset is present (auto-download for local dev only) --
# In K8s the corpus is pre-hydrated on a read-only PVC by 00-init-corpora,
# so we skip the download branch entirely when the three required inputs
# already exist under $DATA.
if [ ! -s "$DATA/corpus.jsonl" ] || [ ! -s "$DATA/queries.jsonl" ] || [ ! -s "$DATA/qrels/test.tsv" ]; then
  mkdir -p "$BEIR_ROOT"
  if [ ! -s "$ARCHIVE" ]; then
    echo "[trec-covid] downloading $ARCHIVE_URL (~200 MB) ..." >&2
    curl -fSL --retry 3 -o "$ARCHIVE" "$ARCHIVE_URL"
  fi
  echo "[trec-covid] extracting to $BEIR_ROOT ..." >&2
  ( cd "$BEIR_ROOT" && unzip -oq "$ARCHIVE" )
fi

# -- Step 2: convert corpus.jsonl -> bulk NDJSON (idempotent) ---------------
# Prefer a pre-converted $DATA/corpus.ndjson when present (local dev cache);
# otherwise materialize into the scratch $TMP dir so this script works on a
# read-only BEIR mount (the K8s gate case).
if [ -s "$DATA/corpus.ndjson" ]; then
  NDJSON="$DATA/corpus.ndjson"
else
  NDJSON="$TMP/corpus.ndjson"
  jq -rc --arg idx "$INDEX" '[
    {"index":{"_id":._id,"_index":$idx}},
    {"id":._id,"title":.title,"text":.text}
  ] | .[] | tostring' "$DATA/corpus.jsonl" > "$NDJSON"
fi

# -- Step 3: (re)create index ----------------------------------------------
curl -fsS -X DELETE "$URL/$INDEX" >/dev/null 2>&1 || true
http_request "create index $INDEX" PUT "$URL/$INDEX" -H 'Content-Type: application/json' \
  -d '{"mappings":{"properties":{"title":{"type":"text"},"text":{"type":"text"}}}}' >/dev/null

# Bulk ingest. TREC-COVID is ~200 MB; ship it in chunks below Surch's
# 16 MiB `_bulk` body cap. Keep the size operator-visible so K8s can override
# it without editing the script.
#
# Pair-aware chunking: every NDJSON _bulk line comes as (action, source) pairs.
# Plain `split -C` cuts on line boundaries but ignores pair boundaries, which
# leaves a stranded `index` action at the end of one chunk and breaks the next
# `_bulk` POST with `missing source line after \`index\` action`. We chunk in
# awk by accumulating bytes only at pair boundaries.
parse_size_to_bytes() {
  local raw="${1:?size}"
  case "$raw" in
    *[kK])  printf '%s' "$(( ${raw%[kK]} * 1024 ))" ;;
    *[mM])  printf '%s' "$(( ${raw%[mM]} * 1024 * 1024 ))" ;;
    *[gG])  printf '%s' "$(( ${raw%[gG]} * 1024 * 1024 * 1024 ))" ;;
    *[0-9]) printf '%s' "$raw" ;;
    *)
      echo "[$SCRIPT_NAME] invalid TREC_COVID_BULK_CHUNK_SIZE='$raw'" >&2
      return 2
      ;;
  esac
}
t0=${EPOCHREALTIME}
chunk_max_bytes=$(parse_size_to_bytes "$TREC_COVID_BULK_CHUNK_SIZE")
awk -v out="$TMP/bulk" -v maxb="$chunk_max_bytes" '
  BEGIN { i = 0; sz = 0; cf = sprintf("%s.%04d", out, i); action = "" }
  {
    if (NR % 2 == 1) { action = $0; next }
    pair = length(action) + 1 + length($0) + 1
    if (sz + pair > maxb && sz > 0) {
      close(cf); i++
      cf = sprintf("%s.%04d", out, i); sz = 0
    }
    print action > cf
    print $0 > cf
    sz += pair
  }
  END {
    if (NR % 2 == 1) {
      printf "[trec-covid-ndcg.sh] odd line count in %s (NR=%d) — unpaired action\n", FILENAME, NR > "/dev/stderr"
      exit 2
    }
    if (cf != "") close(cf)
  }
' "$NDJSON"
for chunk in "$TMP"/bulk.*; do
  # Defence-in-depth: each chunk must have an even line count (action+source pairs).
  chunk_lines=$(wc -l < "$chunk")
  if [ "$(( chunk_lines % 2 ))" -ne 0 ]; then
    echo "[$SCRIPT_NAME] $(basename "$chunk") has $chunk_lines lines (odd) — refusing to POST" >&2
    exit 22
  fi
  bulk_response=$(http_request "bulk ingest $INDEX chunk $(basename "$chunk")" POST "$URL/_bulk" -H 'Content-Type: application/x-ndjson' \
    --data-binary "@$chunk")
  if ! jq -e '.errors == false' >/dev/null <<<"$bulk_response"; then
    echo "[$SCRIPT_NAME] bulk ingest $INDEX chunk $(basename "$chunk") reported item errors" >&2
    exit 1
  fi
done
t1=${EPOCHREALTIME}
bulk_ms=$(awk -v a="$t0" -v b="$t1" 'BEGIN { printf "%.1f", (b-a)*1000 }')
http_request "refresh $INDEX" POST "$URL/$INDEX/_refresh" >/dev/null
corpus_docs=$(awk 'NF { count++ } END { print count + 0 }' "$DATA/corpus.jsonl")
count_response=$(http_request "count $INDEX" GET "$URL/$INDEX/_count")
indexed_docs=$(jq -er '.count | if type == "number" and . >= 0 and floor == . then . else error("invalid count") end' <<<"$count_response") || {
  echo "[$SCRIPT_NAME] malformed count response for $INDEX" >&2
  exit 1
}
if [ "$indexed_docs" -ne "$corpus_docs" ]; then
  echo "[$SCRIPT_NAME] indexed $indexed_docs documents in $INDEX, expected $corpus_docs" >&2
  exit 1
fi

# -- Step 4: prepare qrels + queries ---------------------------------------
# qrels format: query-id<TAB>corpus-id<TAB>score   (score in {0,1,2}, header line)
awk -F'\t' 'NR>1 && $3>0 { print $1 }' "$DATA/qrels/test.tsv" | sort -u > "$TMP/test_qids.txt"
total_queries=$(wc -l < "$TMP/test_qids.txt")
if [ "$total_queries" -eq 0 ]; then
  echo "[$SCRIPT_NAME] $DATA/qrels/test.tsv has no positive test qrel" >&2
  exit 1
fi

awk -F'\t' 'NR>1 && $3>0 { print $1"\t"$2"\t"$3 }' "$DATA/qrels/test.tsv" \
  | sort -k1,1 > "$TMP/qrels.tsv"

jq -r '"\(._id)\t\(.text)"' "$DATA/queries.jsonl" > "$TMP/queries.tsv"

cum_ndcg=0
cum_recall=0
processed=0
empty_pages=0
while read -r qid; do
  qtext=$(awk -F'\t' -v q="$qid" '$1==q{print $2; exit}' "$TMP/queries.tsv")
  if [ -z "$qtext" ]; then
    echo "[$SCRIPT_NAME] missing or empty query text for positive-qrel qid=$qid in $DATA" >&2
    exit 1
  fi
  qjson=$(printf '%s' "$qtext" | jq -Rsa . | sed 's/^"//;s/"$//')
  body=$(printf '{"query":{"multi_match":{"query":"%s","fields":["title","text"]}},"size":10,"track_total_hits":true}' "$qjson")
  resp=$(http_request "search $INDEX qid=$qid" POST "$URL/$INDEX/_search" -H 'Content-Type: application/json' --data "$body")
  top10=$(jq -r '.hits.hits[]._id' <<<"$resp")
  if [ -z "$top10" ]; then
    # Empty page: NDCG 0 for this query, counted in the denominator and
    # reported separately — never silently dropped.
    empty_pages=$((empty_pages+1))
    processed=$((processed+1))
    continue
  fi
  # NDCG@10 with graded relevance: gain = 2^rel - 1
  # IDCG@10 = sort all relevant docs for this qid by rel desc, take top 10
  ndcg=$(awk -v qid="$qid" -v rels_file="$TMP/qrels.tsv" -v top="$top10" '
  # gain = 2^rel - 1 by doubling: busybox awk can be built without libm
  # (CONFIG_FEATURE_AWK_LIBM) and then has no ^. BEIR qrels are integer graded.
  function gain(r,   g, i) {
    g = 1
    for (i = 0; i < r; i++) g *= 2
    return g - 1
  }
  BEGIN {
    # 1/log2(rank+1) for rank 1..10, same reason: no log() without libm.
    disc[1] = 1
    disc[2] = 0.63092975357145742
    disc[3] = 0.5
    disc[4] = 0.43067655807339306
    disc[5] = 0.38685280723454163
    disc[6] = 0.35620718710802218
    disc[7] = 0.33333333333333331
    disc[8] = 0.31546487678572871
    disc[9] = 0.30102999566398114
    disc[10] = 0.28906482631788782
    n_rel = 0
    while ((getline line < rels_file) > 0) {
      split(line, f, "\t")
      if (f[1] == qid) {
        rel[f[2]] = f[3] + 0
        rels[n_rel++] = f[3] + 0
      }
    }
    close(rels_file)
    # Sort rels desc (simple insertion sort, n_rel is small per query)
    for (i = 1; i < n_rel; i++) {
      v = rels[i]; j = i - 1
      while (j >= 0 && rels[j] < v) { rels[j+1] = rels[j]; j-- }
      rels[j+1] = v
    }
    cap = (n_rel < 10 ? n_rel : 10)
    idcg = 0
    for (i = 0; i < cap; i++) idcg += gain(rels[i]) * disc[i+1]
    if (idcg == 0) { print "0.0"; exit }
    dcg = 0
    rank = 0
    split(top, hits, "\n")
    # split() numbers its elements 1..n in POSIX awk; iterate by numeric index.
    n_hits = 0
    for (k in hits) if (hits[k] != "") n_hits++
    for (k = 1; k <= n_hits; k++) {
      if (hits[k] == "") continue
      rank++
      if (rank > 10) break
      if (hits[k] in rel) dcg += gain(rel[hits[k]]) * disc[rank]
    }
    printf "%.6f\n", dcg/idcg
  }')
  # Recall@10 = | top10 ∩ relevant | / | relevant |
  recall=$(awk -v qid="$qid" -v rels_file="$TMP/qrels.tsv" -v top="$top10" '
  BEGIN {
    n_rel = 0
    while ((getline line < rels_file) > 0) {
      split(line, f, "\t")
      if (f[1] == qid) { rel[f[2]] = 1; n_rel++ }
    }
    close(rels_file)
    if (n_rel == 0) { print "0.0"; exit }
    n = split(top, hits, "\n")
    hit = 0
    rank = 0
    for (k = 1; k <= n; k++) {
      if (hits[k] == "") continue
      rank++
      if (rank > 10) break
      if (hits[k] in rel) hit++
    }
    printf "%.6f\n", hit / n_rel
  }')
  cum_ndcg=$(awk -v a="$cum_ndcg" -v b="$ndcg" 'BEGIN { printf "%.6f", a+b }')
  cum_recall=$(awk -v a="$cum_recall" -v b="$recall" 'BEGIN { printf "%.6f", a+b }')
  processed=$((processed+1))
done < "$TMP/test_qids.txt"

if [ "$processed" -ne "$total_queries" ]; then
  echo "[$SCRIPT_NAME] processed $processed queries but expected $total_queries" >&2
  exit 1
fi

avg_ndcg=$(awk -v c="$cum_ndcg" -v n="$processed" 'BEGIN { if (n>0) printf "%.4f", c/n; else print "n/a" }')
avg_recall=$(awk -v c="$cum_recall" -v n="$processed" 'BEGIN { if (n>0) printf "%.4f", c/n; else print "n/a" }')

{
  echo "## trec-covid-ndcg label=$LABEL  $(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "url=$URL bulk_ms=$bulk_ms"
  echo "queries_processed=$processed (out of $total_queries unique test qids)"
  echo "empty_pages=$empty_pages (out of $total_queries unique test qids)"
  echo "NDCG@10 = $avg_ndcg (Lucene/Anserini baseline: 0.595)"
  echo "Recall@10 = $avg_recall"
} >>"$OUT" 2>&1
