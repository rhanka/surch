#!/usr/bin/env bash
# Surch must answer the same bytes after a restart on the same index
# (spec/Q748_SCORE_STABILITY.md).
#
# Loads the committed 1000-document slice once into a new SURCH_DATA_DIR and
# records reference responses. Then restarts the server RESTARTS times
# (default 3, minimum 2) on that directory and compares every response with its
# reference. Only `took` is normalised: scores, ids, order and totals are
# compared as they are. A difference, a dead server or a read error fails the
# run. Nothing is timed.
#
# Meant for CI. Logs and responses stay in a new `mktemp -d` directory; this
# script deletes nothing.
#
# Usage: [RESTARTS=3] q748-restart-stability.sh <surch-api binary> <mapping.json>
set -euo pipefail
export LC_ALL=C

usage='usage: q748-restart-stability.sh <surch-api release binary> <mapping.json>'
BIN=$(realpath -e -- "${1:?$usage}")
MAPPING=$(realpath -e -- "${2:?$usage}")
SLICE=$(realpath -e -- "$(dirname -- "$0")/../../tests/matchid_compat/deces/slice-1000.ndjson")
RESTARTS=${RESTARTS:-3}
if ! [[ $RESTARTS =~ ^[0-9]{1,3}$ ]] || ((10#$RESTARTS < 2)); then
  echo "RESTARTS must be an integer from 2 to 999, got: $RESTARTS" >&2
  exit 2
fi
RESTARTS=$((10#$RESTARTS))

DOCS=1000
PORT=17793
URL=http://127.0.0.1:$PORT
JSON='content-type: application/json'
WAIT=60 # seconds, the limit of every wait

# The slice holds 33 MOREAU and 31 MOREL, and MOREAU reaches MOREL in two
# edits: 64 matches for a page of 50, cut inside a group of equal scores.
FUZZY_TIES='{"query":{"fuzzy":{"NOM":{"value":"MOREAU","fuzziness":"AUTO"}}},"size":50}'
# The case behind query 748: both tokens reach MOREL, with document frequency
# 33 in one group and 31 in the other. One of the two is kept and sets the score.
FUZZY_748='{"query":{"match":{"NOM":{"query":"MOREAU MOREL","fuzziness":"AUTO"}}},"size":50}'
# The nesting of query 748, with an exact and a fuzzy clause on a second field.
NESTED_748='{"query":{"bool":{"must":[{"bool":{"must":[{"match":{"NOM":{"query":"MOREAU MOREL","fuzziness":"AUTO"}}}],"should":[{"match":{"PRENOMS":"GERARD BERNARD"}},{"match":{"PRENOMS":{"query":"GERARD BERNARD","fuzziness":"AUTO"}}}]}}]}},"size":50}'

WORK=$(mktemp -d "${RUNNER_TEMP:-/tmp}/q748-restart-stability.XXXXXX")
DATA=$WORK/data
REF=$WORK/reference
mkdir "$DATA"
SERVER_PID=
SERVER_ORIGIN=
SERVER_LOG=
IDENTICAL=true

fail() {
  echo "FAIL: $*" >&2
  if [ -n "$SERVER_LOG" ]; then
    echo "--- end of $SERVER_LOG" >&2
    tail -n 40 -- "$SERVER_LOG" >&2 || true
  fi
  echo "evidence=$WORK" >&2
  exit 1
}

# Parent PID and start time of a process: fields 4 and 22 of /proc/PID/stat.
# The command name (field 2) is cut first, as it may contain spaces.
process_origin() {
  local stat fields
  stat=$(cat "/proc/$1/stat" 2>/dev/null) || return 1
  read -r -a fields <<<"${stat##*) }"
  echo "${fields[1]} ${fields[19]}"
}

# Same parent and same start time as at launch: the PID was not reused, so no
# other process can be signalled.
is_our_child() {
  [ -n "$SERVER_ORIGIN" ] && [ "$(process_origin "$SERVER_PID")" = "$SERVER_ORIGIN" ]
}

is_our_server() {
  is_our_child && [ "$(readlink "/proc/$SERVER_PID/exe")" = "$BIN" ]
}

cleanup() {
  local status=$? tries=100
  trap - EXIT
  if is_our_child; then
    kill -TERM "$SERVER_PID" || true
    while is_our_child && [ "$tries" -gt 0 ]; do
      sleep 0.1
      tries=$((tries - 1))
    done
    if is_our_child; then
      kill -KILL "$SERVER_PID" || true
    fi
  fi
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# curl exits with 7 when the connection is refused: nothing listens there.
port_is_free() {
  local status=0
  curl -s -o /dev/null --max-time 5 "$URL/" || status=$?
  [ "$status" -eq 7 ]
}

server_answers() {
  curl -sf -o /dev/null --max-time 5 "$URL/"
}

first_query_answers() {
  curl -sf -o /dev/null --max-time 5 -XPOST "$URL/deces/_search?request_cache=false" \
    -H "$JSON" --data-binary '{"query":{"match":{"NOM":"MARTIN"}},"size":1}'
}

# wait_for <what> <command...>: polls the command as long as the server lives.
wait_for() {
  local what=$1 deadline=$((SECONDS + WAIT))
  shift
  until "$@"; do
    kill -0 "$SERVER_PID" 2>/dev/null || fail "the server died before: $what"
    [ "$SECONDS" -lt "$deadline" ] || fail "still waiting after $WAIT s: $what"
    sleep 0.05
  done
}

# start_server <label>: the label names the log file.
start_server() {
  port_is_free || fail "port $PORT is already in use"
  SERVER_LOG=$WORK/$1.log
  SURCH_HOST=127.0.0.1 SURCH_PORT=$PORT SURCH_DATA_DIR=$DATA "$BIN" >"$SERVER_LOG" 2>&1 &
  SERVER_PID=$!
  echo "$SERVER_PID" >"$WORK/server.pid"
  SERVER_ORIGIN=$(process_origin "$SERVER_PID") || fail "the server exited at once"
  wait_for "HTTP answer" server_answers
  is_our_server || fail "PID $SERVER_PID does not run $BIN"
  echo "== $1: server PID $SERVER_PID"
}

# Planned shutdown (SIGTERM), then waits for the process and for the port.
stop_server() {
  local status=0 deadline=$((SECONDS + WAIT))
  is_our_server || fail "PID $SERVER_PID is no longer the server started here"
  kill -TERM "$SERVER_PID" || fail "cannot signal the server"
  while kill -0 "$SERVER_PID" 2>/dev/null; do
    [ "$SECONDS" -lt "$deadline" ] || fail "the server still runs $WAIT s after SIGTERM"
    sleep 0.05
  done
  wait "$SERVER_PID" || status=$?
  SERVER_PID=
  SERVER_ORIGIN=
  [ "$status" -eq 0 ] || fail "the server stopped with status $status"
  until port_is_free; do
    [ "$SECONDS" -lt "$deadline" ] || fail "port $PORT is still open"
    sleep 0.05
  done
}

# request <name> <output file> <curl arguments...>: HTTP 200 or failure.
request() {
  local name=$1 out=$2 code
  shift 2
  code=$(curl -sS --max-time 60 -o "$out" -w '%{http_code}' "$@") || fail "$name: no response"
  [ "$code" = 200 ] || fail "$name: HTTP $code: $(head -c 2000 "$out")"
}

# check <name> <file> <jq filter>: the filter must be true.
check() {
  jq -e "$3" "$2" >/dev/null || fail "$1: expected $3"
}

sha256() {
  sha256sum -- "$1" | cut -d ' ' -f 1
}

load_once() {
  request create-index "$WORK/create-index.json" -XPUT "$URL/deces" \
    -H "$JSON" --data-binary @"$MAPPING"
  check create-index "$WORK/create-index.json" '.acknowledged == true'
  request bulk "$WORK/bulk.json" -XPOST "$URL/_bulk" \
    -H 'content-type: application/x-ndjson' --data-binary @"$SLICE"
  check bulk "$WORK/bulk.json" ".errors == false and (.items | length) == $DOCS"
  request refresh "$WORK/refresh.json" -XPOST "$URL/deces/_refresh"
  check refresh "$WORK/refresh.json" '._shards.failed == 0'
}

# search <directory> <name> <body>: keeps the raw and the normalised response.
search() {
  local raw=$1/raw/$2.json
  request "$2" "$raw" -XPOST "$URL/deces/_search?request_cache=false" \
    -H "$JSON" --data-binary "$3"
  check "$2" "$raw" '.timed_out == false and ._shards.failed == 0'
  sed -E 's/"took":[0-9]+/"took":0/' "$raw" >"$1/$2.json"
}

# composite_body <after key or null>
composite_body() {
  jq -cn --argjson after "$1" '
    {size: 25, sources: [{sex: {terms: {field: "SEXE"}}}, {place: {terms: {field: "COMMUNE_DECES"}}}]}
    | if $after == null then . else . + {after: $after} end
    | {size: 0, query: {match_all: {}}, aggs: {by_sex_and_place: {composite: .}}}'
}

# record <directory>: all the responses of one pass.
record() {
  local dir=$1 page=1 after=null body name
  mkdir "$dir" "$dir/raw"
  request count "$dir/count.json" -XPOST "$URL/deces/_count" \
    -H "$JSON" --data-binary '{"query":{"match_all":{}}}'
  check count "$dir/count.json" ".count == $DOCS and ._shards.failed == 0"
  search "$dir" fuzzy-ties "$FUZZY_TIES"
  search "$dir" fuzzy-748 "$FUZZY_748"
  search "$dir" nested-748 "$NESTED_748"
  # Follows `after_key` up to the empty page, which has none.
  while [ "$page" -eq 1 ] || [ "$after" != null ]; do
    [ "$page" -le 9 ] || fail "the composite pages do not end"
    name=composite-page-$page
    body=$(composite_body "$after") || fail "$name: cannot build the request"
    search "$dir" "$name" "$body"
    after=$(jq -c '.aggregations.by_sex_and_place.after_key' "$dir/$name.json") ||
      fail "$name: cannot read after_key"
    page=$((page + 1))
  done
}

# An empty or tie-free reference would make the comparison meaningless.
check_reference() {
  local file name
  for name in fuzzy-ties fuzzy-748 nested-748; do
    file=$REF/$name.json
    check "$name" "$file" '.hits.total.value > (.hits.hits | length)'
    check "$name" "$file" '[.hits.hits[]._score] | length > (unique | length)'
    jq -r --arg name "$name" '"\($name): \(.hits.total.value) matches, \(.hits.hits | length) on the page, \([.hits.hits[]._score] | unique | length) distinct scores"' "$file"
  done
  # The page ends inside a group of equal scores: the order of ties is compared.
  check fuzzy-ties "$REF/fuzzy-ties.json" '.hits.hits | length > 1 and .[-1]._score == .[-2]._score'
  jq -es "[.[].aggregations.by_sex_and_place.buckets | select(length > 0)]
    | length > 1 and ([.[][].doc_count] | add) == $DOCS" "$REF"/composite-page-*.json >/dev/null ||
    fail "composite: expected several pages holding $DOCS documents"
  for file in "$REF"/*.json; do
    echo "reference  $(sha256 "$file")  ${file##*/}"
  done
}

# One line per hit or bucket, to show where two responses differ.
rows() {
  jq -c '(.hits.hits[]? | [._id, ._score]), .aggregations[]?.buckets[]?' "$1"
}

# list_responses <directory>: writes the names of its normalised responses to
# <directory>.list. raw/ is left out. No response or a read error is a failure.
list_responses() {
  (cd -- "$1" && ls -1 -- *.json) >"$1.list" || fail "cannot list the responses of $1"
}

# compare <directory>: one pass against the reference. A difference sets
# IDENTICAL to false, which fails the run once every response was compared.
compare() {
  local dir=$1 file name status=0
  list_responses "$REF"
  list_responses "$dir"
  diff -- "$REF.list" "$dir.list" || status=$?
  [ "$status" -le 1 ] || fail "cannot compare the lists of responses"
  if [ "$status" -eq 1 ]; then
    IDENTICAL=false
    echo "DIFFERENT  list of responses"
  fi
  for file in "$REF"/*.json; do
    name=${file##*/}
    [ -e "$dir/$name" ] || continue # reported just above
    status=0
    cmp -- "$file" "$dir/$name" || status=$?
    [ "$status" -le 1 ] || fail "cannot compare $dir/$name"
    if [ "$status" -eq 0 ]; then
      echo "identical  $(sha256 "$dir/$name")  $name"
    else
      IDENTICAL=false
      echo "DIFFERENT  $(sha256 "$dir/$name")  $name, reference $(sha256 "$file")"
      diff <(rows "$file") <(rows "$dir/$name") | head -n 20 || true
    fi
  done
}

start_server reference
load_once
record "$REF"
check_reference

for ((i = 1; i <= RESTARTS; i++)); do
  stop_server
  start_server "restart-$i"
  wait_for "first query" first_query_answers
  record "$WORK/restart-$i"
  compare "$WORK/restart-$i"
done
stop_server

responses=("$REF"/*.json)
cat <<EOF
== summary
fixture=${SLICE##*/}
fixture_sha256=$(sha256 "$SLICE")
mapping_sha256=$(sha256 "$MAPPING")
count=$(jq .count "$REF/count.json")
restarts=$RESTARTS
responses_per_pass=${#responses[@]}
responses_sha256=$(cat "${responses[@]}" | sha256sum | cut -d ' ' -f 1)
responses_identical=$IDENTICAL
evidence=$WORK
EOF
[ "$IDENTICAL" = true ] || fail "Surch does not give the same responses after a restart"
