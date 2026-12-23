#!/usr/bin/env bash
# SciFact BEIR NDCG@10 parity test against a BM25-only engine.
# Usage: scifact-ndcg.sh <label> <out_file> <url>
#
# Indexes SciFact corpus, runs all 300 test queries, computes NDCG@10
# per query, averages, compares with Lucene/Anserini baseline 0.688.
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
INDEX="scifact"
# Per-request curl timeout (B1): a slow/hung engine must abort the run
# (curl rc 28 via http_request) instead of hanging or being censored.
BENCH_HTTP_TIMEOUT="${BENCH_HTTP_TIMEOUT:-120}"
case "$BENCH_HTTP_TIMEOUT" in
  ''|*[!0-9]*|0) echo "[scifact-ndcg.sh] BENCH_HTTP_TIMEOUT must be a positive integer (got '$BENCH_HTTP_TIMEOUT')" >&2; exit 1 ;;
esac
BEIR_ROOT="${BEIR_DIR:-/home/antoinefa/src/surch/target/beir}"
DATA="$BEIR_ROOT/scifact"
TMP=$(mktemp -d)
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

for required in "$DATA/corpus.jsonl" "$DATA/queries.jsonl" "$DATA/qrels/test.tsv"; do
  if [ ! -s "$required" ]; then
    echo "missing SciFact input: $required" >&2
    exit 1
  fi
done

if [ -s "$DATA/corpus.ndjson" ]; then
  NDJSON="$DATA/corpus.ndjson"
else
  NDJSON="$TMP/corpus.ndjson"
  # Convert corpus.jsonl -> bulk NDJSON (index action + source)
  jq -rc --arg idx "$INDEX" '[
    {"index":{"_id":._id,"_index":$idx}},
    {"id":._id,"title":.title,"text":.text}
  ] | .[] | tostring' "$DATA/corpus.jsonl" > "$NDJSON"
fi

curl -fsS -X DELETE "$URL/$INDEX" >/dev/null 2>&1 || true
http_request "create index $INDEX" PUT "$URL/$INDEX" -H 'Content-Type: application/json' \
  -d '{"mappings":{"properties":{"title":{"type":"text"},"text":{"type":"text"}}}}' >/dev/null
corpus_docs=$(awk 'NF { count++ } END { print count + 0 }' "$DATA/corpus.jsonl")
if [ "$corpus_docs" -eq 0 ]; then
  echo "[$SCRIPT_NAME] $DATA/corpus.jsonl has no document" >&2
  exit 1
fi
t0=${EPOCHREALTIME}
bulk_resp=$(http_request "bulk ingest $INDEX" POST "$URL/_bulk" -H 'Content-Type: application/x-ndjson' --data-binary "@$NDJSON")
t1=${EPOCHREALTIME}
bulk_ms=$(awk -v a="$t0" -v b="$t1" 'BEGIN { printf "%.1f", (b-a)*1000 }')
if ! jq -e '.errors == false' >/dev/null <<<"$bulk_resp"; then
  echo "[$SCRIPT_NAME] bulk ingest $INDEX reported item errors" >&2
  exit 1
fi
http_request "refresh $INDEX" POST "$URL/$INDEX/_refresh" >/dev/null
count_response=$(http_request "count $INDEX" GET "$URL/$INDEX/_count")
indexed_docs=$(jq -er '.count | if type == "number" and . >= 0 and floor == . then . else error("invalid count") end' <<<"$count_response") || {
  echo "[$SCRIPT_NAME] malformed count response for $INDEX" >&2
  exit 1
}
if [ "$indexed_docs" -ne "$corpus_docs" ]; then
  echo "[$SCRIPT_NAME] indexed $indexed_docs documents in $INDEX, expected $corpus_docs" >&2
  exit 1
fi

# Extract test query ids and their relevant doc ids from qrels
# Format: query-id<TAB>corpus-id<TAB>score
awk -F'\t' 'NR>1 && $3>0 { print $1 }' "$DATA/qrels/test.tsv" | sort -u > "$TMP/test_qids.txt"
total_queries=$(wc -l < "$TMP/test_qids.txt")
if [ "$total_queries" -eq 0 ]; then
  echo "[$SCRIPT_NAME] $DATA/qrels/test.tsv has no positive test qrel" >&2
  exit 1
fi

# Build qid -> {rel_doc_id : score} map (TSV "qid<TAB>doc<TAB>score")
awk -F'\t' 'NR>1 && $3>0 { print $1"\t"$2"\t"$3 }' "$DATA/qrels/test.tsv" \
  | sort -k1,1 > "$TMP/qrels.tsv"

# Build qid -> query text map
jq -r '"\(._id)\t\(.text)"' "$DATA/queries.jsonl" > "$TMP/queries.tsv"

cum_ndcg=0
processed=0
empty_pages=0
recall_count=0  # number of queries with at least 1 relevant doc found in top-10
while read -r qid; do
  qtext=$(awk -F'\t' -v q="$qid" '$1==q{print $2; exit}' "$TMP/queries.tsv")
  if [ -z "$qtext" ]; then
    echo "[$SCRIPT_NAME] missing or empty query text for positive-qrel qid=$qid in $DATA" >&2
    exit 1
  fi
  # Escape for JSON
  qjson=$(printf '%s' "$qtext" | jq -Rsa . | sed 's/^"//;s/"$//')
  body=$(printf '{"query":{"multi_match":{"query":"%s","fields":["title","text"]}},"size":10,"track_total_hits":false}' "$qjson")
  resp=$(http_request "search $INDEX qid=$qid" POST "$URL/$INDEX/_search" -H 'Content-Type: application/json' --data "$body")
  # Top hit ids in rank order
  top10=$(jq -r '.hits.hits[]._id' <<<"$resp")
  if [ -z "$top10" ]; then
    # Empty page: NDCG 0 for this query, counted in the denominator and
    # reported separately — never silently dropped.
    empty_pages=$((empty_pages+1))
    processed=$((processed+1))
    continue
  fi
  # Compute DCG@10 from binary relevance (score=1 for relevant, 0 otherwise)
  # and IDCG@10 = sum over r=1..min(R,10) of 1/log2(r+1) where R = number of relevant
  ndcg=$(awk -v qid="$qid" -v rels_file="$TMP/qrels.tsv" -v top="$top10" '
  BEGIN {
    # 1/log2(rank+1) for rank 1..10, as constants: busybox awk can be built
    # without libm (CONFIG_FEATURE_AWK_LIBM) and then has no log() and no ^.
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
    # Load rels for this qid
    n_rel = 0
    while ((getline line < rels_file) > 0) {
      split(line, f, "\t")
      if (f[1] == qid) {
        rel[f[2]] = f[3]
        n_rel++
      }
    }
    close(rels_file)
    # IDCG@10
    idcg = 0
    cap = (n_rel < 10 ? n_rel : 10)
    for (i = 1; i <= cap; i++) idcg += disc[i]
    if (idcg == 0) { print "0.0"; exit }
    # DCG@10 over the hit list
    dcg = 0
    rank = 0
    n = split(top, hits, "\n")
    # Rank order: `for (i in hits)` iterates in unspecified order (mawk,
    # busybox awk), which scrambles the DCG positions.
    for (i = 1; i <= n; i++) {
      if (hits[i] == "") continue
      rank++
      if (rank > 10) break
      if (hits[i] in rel) {
        dcg += disc[rank]
      }
    }
    printf "%.6f\n", dcg/idcg
  }')
  # Check recall@10
  found=$(awk -v top="$top10" -v rels_file="$TMP/qrels.tsv" -v qid="$qid" '
  BEGIN {
    while ((getline line < rels_file) > 0) {
      split(line, f, "\t")
      if (f[1] == qid) rel[f[2]] = 1
    }
    close(rels_file)
    n = split(top, hits, "\n")
    for (i in hits) if (hits[i] in rel) { print 1; exit }
    print 0
  }')
  cum_ndcg=$(awk -v a="$cum_ndcg" -v b="$ndcg" 'BEGIN { printf "%.6f", a+b }')
  recall_count=$((recall_count + found))
  processed=$((processed+1))
done < "$TMP/test_qids.txt"

if [ "$processed" -ne "$total_queries" ]; then
  echo "[$SCRIPT_NAME] processed $processed queries but expected $total_queries" >&2
  exit 1
fi

avg_ndcg=$(awk -v c="$cum_ndcg" -v n="$processed" 'BEGIN { if (n>0) printf "%.4f", c/n; else print "n/a" }')
recall=$(awk -v r="$recall_count" -v n="$processed" 'BEGIN { if (n>0) printf "%.4f", r/n; else print "n/a" }')

{
  echo "## scifact-ndcg label=$LABEL  $(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "url=$URL bulk_ms=$bulk_ms"
  echo "queries_processed=$processed (out of $total_queries unique test qids)"
  echo "empty_pages=$empty_pages (out of $total_queries unique test qids)"
  echo "NDCG@10 = $avg_ndcg (Lucene/Anserini baseline: 0.688)"
  echo "Recall@10 = $recall"
} >>"$OUT" 2>&1
