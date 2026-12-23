#!/usr/bin/env bash
# fail-closed.sh — light regression tests for the B1 fail-closed bench
# qualification scripts (no engine build, no container, no server stack:
# fake curl shims and one throwaway python http.server for run-pair).
#
# Coverage:
#   rss-sample.sh        CPU-once-per-window, pid-death -> exit 2 incomplete
#   lib-pair-validate.sh output validity + JSON escaping (unit)
#   run-pair.sh          leg exit codes, empty output, verdict pass/fail
#   artillery-replay.sh  offered accounting, HTTP 500, curl timeout, bulk errors,
#                        empty index (_count gate), HTTP 200 with 0 hits
#   scifact-ndcg.sh      bulk errors, HTTP 500, missing query text, empty pages
#   insee-bench.sh       bulk errors fail, clean run passes
#   bench.sh             clean run passes under set -euo pipefail
#   deces-backend-load.ts via tests/deces-backend-load-test.mjs (node)
#   bash -n on every scripts/bench/*.sh
#
# Usage: bash scripts/bench/tests/fail-closed.sh
# Exit 0 iff every check passes. Requires: bash, jq, python3, node.
set -u

TEST_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BENCH_DIR="$(cd "$TEST_DIR/.." && pwd)"
REPO_ROOT="$(cd "$BENCH_DIR/../.." && pwd)"
TMP="$(mktemp -d "$REPO_ROOT/.bench-failclosed.XXXXXX")"

PASS=0
FAIL=0
BG_PIDS=""

cleanup() {
  for p in $BG_PIDS; do
    kill "$p" 2>/dev/null || true
  done
  # run-pair stub servers (python http.server on per-case free ports) are
  # grandchildren of run-pair.sh and may outlive its stop_surch pid — reap
  # them by their unique port patterns before deleting the skeleton.
  for port in ${SK_PORTS:-}; do
    pkill -f "http.server $port --bind" 2>/dev/null || true
  done
  rm -rf "$TMP"
}
trap cleanup EXIT

ok() {
  PASS=$((PASS + 1))
  printf 'ok   %s\n' "$1"
}
bad() {
  FAIL=$((FAIL + 1))
  printf 'FAIL %s\n' "$1"
}
# check_rc <label> <expected_rc> <actual_rc>
check_rc() {
  if [ "$3" -eq "$2" ]; then ok "$1 (rc=$3)"; else bad "$1 (expected rc=$2, got rc=$3)"; fi
}
check_contains() {
  # check_contains <label> <file> <fixed-string>
  if grep -qF -- "$3" "$2" 2>/dev/null; then ok "$1"; else bad "$1 (missing '$3' in $2)"; fi
}
check_jq() {
  # check_jq <label> <file> <jq-filter>
  if jq -e "$3" "$2" >/dev/null 2>&1; then ok "$1"; else bad "$1 (jq '$3' false on $2)"; fi
}

for tool in jq python3 node; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    printf 'SKIP whole suite: %s not found\n' "$tool"
    exit 0
  fi
done

echo "== syntax: bash -n scripts/bench/*.sh =="
for f in "$BENCH_DIR"/*.sh; do
  if bash -n "$f" 2>"$TMP/syntax.err"; then ok "bash -n $(basename "$f")"; else bad "bash -n $(basename "$f"): $(cat "$TMP/syntax.err")"; fi
done

echo "== rss-sample.sh =="
sleep 4 & p=$!; BG_PIDS="$BG_PIDS $p"
bash "$BENCH_DIR/rss-sample.sh" "$p" 2 "$TMP/rss-ok.json"; check_rc "rss complete window exits 0" 0 $?
check_jq "rss complete=true samples=2" "$TMP/rss-ok.json" '.complete == true and .samples == 2 and .pid_died == false'
check_jq "rss cpu_seconds present >= 0" "$TMP/rss-ok.json" '.cpu_seconds != null and .cpu_seconds >= 0 and .cpu_ticks_hz > 0'
wait "$p" 2>/dev/null

bash -c 'while :; do :; done' & p=$!; BG_PIDS="$BG_PIDS $p"
bash "$BENCH_DIR/rss-sample.sh" "$p" 2 "$TMP/rss-spin.json"; check_rc "rss spinning pid exits 0" 0 $?
check_jq "rss cpu_seconds > 0 for spinning pid" "$TMP/rss-spin.json" '.cpu_seconds > 0'
kill "$p" 2>/dev/null; wait "$p" 2>/dev/null

sleep 0.2 & p=$!; BG_PIDS="$BG_PIDS $p"
bash "$BENCH_DIR/rss-sample.sh" "$p" 4 "$TMP/rss-died.json"; check_rc "rss pid-died-mid-window exits 2" 2 $?
check_jq "rss incomplete JSON (complete=false cpu=null)" "$TMP/rss-died.json" '.complete == false and .pid_died == true and .cpu_seconds == null and .cpu_end_ticks == null'
wait "$p" 2>/dev/null

bash "$BENCH_DIR/rss-sample.sh" 999999 1 "$TMP/rss-dead.json" 2>/dev/null; rc=$?
if [ "$rc" -ne 0 ]; then ok "rss dead pid rejected (rc=$rc)"; else bad "rss dead pid accepted"; fi
bash "$BENCH_DIR/rss-sample.sh" 123 abc "$TMP/rss-x.json" 2>/dev/null; check_rc "rss non-integer duration exits 1" 1 $?

echo "== lib-pair-validate.sh (unit) =="
. "$BENCH_DIR/lib-pair-validate.sh"
printf '## report\nrows\n' > "$TMP/valid.out"
printf '' > "$TMP/empty.out"
printf 'no header here\n' > "$TMP/headerless.out"
bench_output_valid "$TMP/valid.out"; check_rc "valid output accepted" 0 $?
bench_output_valid "$TMP/empty.out"; check_rc "empty output rejected" 1 $?
bench_output_valid "$TMP/headerless.out"; check_rc "headerless output rejected" 1 $?
bench_output_valid "$TMP/missing.out"; check_rc "missing output rejected" 1 $?
bench_output_valid ""; check_rc "no-arg output rejected" 1 $?
esc="$(bench_json_escape 'a"b\c')"
if [ "$esc" = 'a\"b\\c' ]; then ok "json escape quote+backslash"; else bad "json escape got '$esc'"; fi

echo "== run-pair.sh (skeleton, fake engines) =="
SK="$TMP/runpair-skel"
mkdir -p "$SK/scripts/bench" "$SK/target/release" "$SK/www"
cp "$BENCH_DIR/run-pair.sh" "$BENCH_DIR/lib-pair-validate.sh" "$SK/scripts/bench/"
for s in opensearch-start opensearch-wait opensearch-stop; do
  printf '#!/usr/bin/env bash\nexit 0\n' > "$SK/scripts/bench/$s.sh"
  chmod +x "$SK/scripts/bench/$s.sh"
done
cat > "$SK/scripts/bench/scifact-ndcg.sh" <<'FAKEEOF'
#!/usr/bin/env bash
label="$1"; out="$2"
case "${FAKE_BENCH_MODE:-ok}" in
  ok) printf '## scifact-ndcg label=%s\nNDCG@10 = 0.7000\n' "$label" >> "$out" ;;
  fail3) printf '## scifact-ndcg label=%s\npartial\n' "$label" >> "$out"; exit 3 ;;
  empty) : ;;
  headerless) printf 'garbage without header\n' >> "$out" ;;
esac
exit 0
FAKEEOF
chmod +x "$SK/scripts/bench/scifact-ndcg.sh"
SK_PORTS=""
free_port() {
  python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()'
}
run_pair_case() {
  # run_pair_case <mode> <out_dir> — fresh free port + stub binary per case,
  # so a stub server leaking past stop_surch cannot poison the next case.
  local port
  port="$(free_port)"
  SK_PORTS="$SK_PORTS $port"
  cat > "$SK/target/release/surch-api" <<PYEOF
#!/usr/bin/env bash
exec python3 -m http.server $port --bind 127.0.0.1 --directory "$SK/www"
PYEOF
  chmod +x "$SK/target/release/surch-api"
  FAKE_BENCH_MODE="$1" SURCH_URL="http://127.0.0.1:$port" OS_URL="http://127.0.0.1:19200" \
    bash "$SK/scripts/bench/run-pair.sh" scifact "$2" >"$2.log" 2>&1
  local rc=$?
  pkill -f "http.server $port --bind" 2>/dev/null || true
  return "$rc"
}
run_pair_case ok "$TMP/pair-ok"; check_rc "run-pair both legs ok exits 0" 0 $?
check_jq "pair.json valid=true verdict=pass" "$TMP/pair-ok/scifact-pair.json" '.valid == true and .verdict == "pass" and .surch_exit_code == 0 and .os_exit_code == 0'

run_pair_case fail3 "$TMP/pair-fail"; rc=$?
if [ "$rc" -ne 0 ]; then ok "run-pair leg exit 3 exits non-zero (rc=$rc)"; else bad "run-pair leg exit 3 accepted"; fi
check_jq "pair.json valid=false exit codes recorded" "$TMP/pair-fail/scifact-pair.json" '.valid == false and .verdict == "fail" and .surch_exit_code == 3 and .os_exit_code == 3'
check_contains "run-pair still ran the os leg after surch failure" "$TMP/pair-fail/scifact-os.out" '## scifact-ndcg'

run_pair_case empty "$TMP/pair-empty"; rc=$?
if [ "$rc" -ne 0 ]; then ok "run-pair empty outputs exit non-zero (rc=$rc)"; else bad "run-pair empty outputs accepted"; fi
check_jq "pair.json empty-output verdict fail despite exit 0 legs" "$TMP/pair-empty/scifact-pair.json" '.valid == false and .surch_exit_code == 0 and .os_exit_code == 0'

echo "== artillery-replay.sh (fake curl) =="
FAKEBIN="$TMP/fakebin-art"
mkdir -p "$FAKEBIN"
cat > "$FAKEBIN/curl" <<'FAKEEOF'
#!/usr/bin/env bash
# Fake curl for artillery-replay: honor -o/-w, route _bulk/_count, modes via env.
# FAKE_EMPTY_PHASE=all|phaseN returns 0 hits (the phase is read from -o).
out=""; has_w=0; bulk=0; count=0; prev=""
for a in "$@"; do
  case "$prev" in -o) out="$a" ;; -w) has_w=1 ;; esac
  case "$a" in *_bulk*) bulk=1 ;; */_count) count=1 ;; esac
  prev="$a"
done
if [ "$bulk" -eq 1 ]; then
  if [ "${FAKE_BULK_ERRORS:-0}" = "1" ]; then printf '{"errors":true,"took":1}\n'; else printf '{"errors":false,"took":1}\n'; fi
  exit 0
fi
if [ "$count" -eq 1 ]; then printf '%s\n' "$FAKE_COUNT_JSON"; exit 0; fi
if [ -n "$out" ]; then
  hits='{"_id":"x1"}'
  [ "$FAKE_EMPTY_PHASE" = all ] && hits=""
  case "$out" in */"$FAKE_EMPTY_PHASE".*) hits="" ;; esac
  printf '{"took":1,"hits":{"hits":[%s]}}' "$hits" > "$out"
fi
if [ "$has_w" -eq 1 ]; then
  case "${FAKE_CURL_MODE:-ok}" in
    ok) printf '200' ;;
    http500) printf '500' ;;
    timeout) printf '000'; exit 28 ;;
  esac
  exit 0
fi
printf '{}\n'
FAKEEOF
chmod +x "$FAKEBIN/curl"
printf 'Jean\tDupont\t19700101\nMarie\tMartin\t19800203\nPaul\tBernard\t19750607\n' > "$TMP/names.tsv"
printf '{}\n' > "$TMP/dummy.ndjson"

# start_artillery <case> <mode> <bulk_errors> <skip_bulk> <count_json> <empty_phase>
# Cases are independent (own output, own mktemp LAT_DIR): run them
# concurrently, then check each recorded exit code.
ART_PIDS=""
start_artillery() {
  local out="$TMP/art-$1.out"
  (
    PATH="$FAKEBIN:$PATH" FAKE_CURL_MODE="$2" FAKE_BULK_ERRORS="$3" SKIP_BULK="$4" \
      FAKE_COUNT_JSON="$5" FAKE_EMPTY_PHASE="$6" \
      ARTILLERY_SCALE=0.02 DATASET="$TMP/dummy.ndjson" \
      bash "$BENCH_DIR/artillery-replay.sh" testlabel "$out" "http://127.0.0.1:9" "$TMP/names.tsv" >"$out.stderr" 2>&1
    echo $? > "$out.rc"
  ) &
  ART_PIDS="$ART_PIDS $!"
}
art_rc() { cat "$TMP/art-$1.out.rc" 2>/dev/null || echo 255; }
check_no_phase() {
  # check_no_phase <label> <case>: no measured phase may have run
  if grep -q 'accounting:' "$TMP/art-$2.out" 2>/dev/null; then bad "$1"; else ok "$1"; fi
}

start_artillery ok         ok      0 1 '{"count":3}' none
start_artillery load       ok      0 0 '{"count":3}' none
start_artillery 500        http500 0 1 '{"count":3}' none
start_artillery timeout    timeout 0 1 '{"count":3}' none
start_artillery bulk       ok      1 0 '{"count":3}' none
start_artillery empty-skip ok      0 1 '{"count":0}' all
start_artillery empty-load ok      0 0 '{"count":0}' all
start_artillery badcount   ok      0 1 '{}'          none
start_artillery nohits     ok      0 1 '{"count":3}' all
start_artillery onephase   ok      0 1 '{"count":3}' phase3
wait $ART_PIDS

check_rc "artillery clean run exits 0" 0 "$(art_rc ok)"
check_contains "artillery phase6 accounting offered=completed=50" "$TMP/art-ok.out" 'phase6 accounting: offered=50 completed=50 errors=0 timeouts=0 nonempty=50'
check_contains "artillery phase1 stats n=2" "$TMP/art-ok.out" 'phase1: n=2'
check_rc "artillery clean run with bulk load exits 0" 0 "$(art_rc load)"

check_rc "artillery HTTP 500 exits 1" 1 "$(art_rc 500)"
check_contains "artillery HTTP 500 accounting errors=50" "$TMP/art-500.out" 'phase6 accounting: offered=50 completed=0 errors=50 timeouts=0'
check_contains "artillery HTTP 500 verdict on stderr" "$TMP/art-500.out.stderr" 'INVALID run'

check_rc "artillery curl timeout exits 1" 1 "$(art_rc timeout)"
check_contains "artillery timeouts counted (not censored)" "$TMP/art-timeout.out" 'phase6 accounting: offered=50 completed=0 errors=50 timeouts=50'

check_rc "artillery bulk errors exits 1" 1 "$(art_rc bulk)"
check_contains "artillery bulk errors message" "$TMP/art-bulk.out.stderr" 'bulk ingest reported item errors'

check_rc "artillery SKIP_BULK empty index exits 1" 1 "$(art_rc empty-skip)"
check_contains "artillery SKIP_BULK empty index message" "$TMP/art-empty-skip.out.stderr" 'count=0 on index'
check_no_phase "artillery SKIP_BULK empty index fails before any phase" empty-skip
check_rc "artillery bulk ok but 0 docs exits 1" 1 "$(art_rc empty-load)"
check_contains "artillery bulk ok but 0 docs message" "$TMP/art-empty-load.out.stderr" 'count=0 on index'
check_no_phase "artillery bulk ok but 0 docs fails before any phase" empty-load
check_rc "artillery unreadable _count exits 1" 1 "$(art_rc badcount)"

check_rc "artillery HTTP 200 with 0 hits exits 1" 1 "$(art_rc nohits)"
check_contains "artillery 0 hits still accounted as completed" "$TMP/art-nohits.out" 'phase6 accounting: offered=50 completed=50 errors=0 timeouts=0 nonempty=0'
check_contains "artillery 0 hits verdict" "$TMP/art-nohits.out.stderr" 'empty_phases=6'
check_rc "artillery single all-empty phase exits 1" 1 "$(art_rc onephase)"
check_contains "artillery single all-empty phase verdict" "$TMP/art-onephase.out.stderr" 'empty_phases=1'

echo "== scifact-ndcg.sh (fake curl) =="
FAKEBIN2="$TMP/fakebin-ndcg"
mkdir -p "$FAKEBIN2"
cat > "$FAKEBIN2/curl" <<'FAKEEOF'
#!/usr/bin/env bash
# Fake curl for the NDCG scripts' http_request: -o file, -w code, -X method,
# URL is the last argument. Routes by URL suffix; modes via env.
out=""; method="GET"; url=""; prev=""
for a in "$@"; do
  case "$prev" in
    -o) out="$a" ;;
    -X) method="$a" ;;
  esac
  prev="$a"; url="$a"
done
write_resp() { [ -n "$out" ] && printf '%s' "$1" > "$out"; return 0; }
case "$url" in
  *_bulk)
    if [ "${FAKE_BULK_ERRORS:-0}" = "1" ]; then write_resp '{"errors":true,"took":1}'; else write_resp '{"errors":false,"took":1}'; fi
    printf '200' ;;
  *_refresh) write_resp '{}'; printf '200' ;;
  *_count) write_resp '{"count":2}'; printf '200' ;;
  *_search)
    case "${FAKE_SEARCH_MODE:-ok}" in
      ok) write_resp '{"hits":{"hits":[{"_id":"d1"}]}}'; printf '200' ;;
      empty) write_resp '{"hits":{"hits":[]}}'; printf '200' ;;
      http500) write_resp '{"error":"boom"}'; printf '500' ;;
    esac ;;
  *) write_resp '{}'; printf '200' ;;
esac
exit 0
FAKEEOF
chmod +x "$FAKEBIN2/curl"
BEIR="$TMP/beir/scifact"
mkdir -p "$BEIR/qrels"
printf '{"_id":"d1","title":"alpha","text":"hello world"}\n{"_id":"d2","title":"beta","text":"another doc"}\n' > "$BEIR/corpus.jsonl"
printf '{"_id":"q1","text":"hello"}\n' > "$BEIR/queries.jsonl"
printf 'query-id\tcorpus-id\tscore\nq1\td1\t1\n' > "$BEIR/qrels/test.tsv"

run_scifact() {
  # run_scifact <search_mode> <bulk_errors> <out>
  PATH="$FAKEBIN2:$PATH" BEIR_DIR="$TMP/beir" FAKE_SEARCH_MODE="$1" FAKE_BULK_ERRORS="$2" \
    bash "$BENCH_DIR/scifact-ndcg.sh" failclosed-test "$3" "http://127.0.0.1:9" >"$3.stderr" 2>&1
  SCI_RC=$?
}
run_scifact ok 0 "$TMP/sci-ok.out"; check_rc "scifact clean run exits 0" 0 "$SCI_RC"
check_contains "scifact NDCG prefix" "$TMP/sci-ok.out" 'NDCG@10 = 1.0000'
check_contains "scifact empty_pages=0 reported" "$TMP/sci-ok.out" 'empty_pages=0'

run_scifact empty 0 "$TMP/sci-empty.out"; check_rc "scifact empty page exits 0" 0 "$SCI_RC"
check_contains "scifact empty_pages=1 reported" "$TMP/sci-empty.out" 'empty_pages=1'
check_contains "scifact empty page NDCG 0" "$TMP/sci-empty.out" 'NDCG@10 = 0.0000'

run_scifact http500 0 "$TMP/sci-500.out"; rc=$SCI_RC
if [ "$rc" -ne 0 ]; then ok "scifact HTTP 500 exits non-zero (rc=$rc)"; else bad "scifact HTTP 500 accepted"; fi

run_scifact ok 1 "$TMP/sci-bulk.out"; check_rc "scifact bulk errors exits 1" 1 "$SCI_RC"
check_contains "scifact bulk errors message" "$TMP/sci-bulk.out.stderr" 'bulk ingest scifact reported item errors'

printf '{"_id":"other","text":"unrelated"}\n' > "$BEIR/queries.jsonl"
run_scifact ok 0 "$TMP/sci-noq.out"; check_rc "scifact missing query text exits 1" 1 "$SCI_RC"
check_contains "scifact missing query text message" "$TMP/sci-noq.out.stderr" 'missing or empty query text'
printf '{"_id":"q1","text":"hello"}\n' > "$BEIR/queries.jsonl"

echo "== bench.sh / insee-bench.sh (fake curl, stdout style) =="
FAKEBIN3="$TMP/fakebin-plain"
mkdir -p "$FAKEBIN3"
cat > "$FAKEBIN3/curl" <<'FAKEEOF'
#!/usr/bin/env bash
# Fake curl (stdout style) for bench.sh / insee-bench*.sh: -fsS calls whose
# stdout is captured. Routes by scanning all args (URL is not always last:
# --data/--data-binary follow it).
route=""
for a in "$@"; do
  case "$a" in
    *_bulk) route=bulk ;;
    *_count) [ -z "$route" ] && route=count ;;
    *_search) [ -z "$route" ] && route=search ;;
  esac
done
case "$route" in
  bulk)
    if [ "${FAKE_BULK_ERRORS:-0}" = "1" ]; then printf '{"took":1,"errors":true}\n'; else printf '{"took":1,"errors":false}\n'; fi ;;
  count) printf '{"count":1}\n' ;;
  search) printf '{"took":1,"hits":{"total":{"value":1},"hits":[{"_id":"x1"}]}}\n' ;;
  *) printf '{}\n' ;;
esac
exit 0
FAKEEOF
chmod +x "$FAKEBIN3/curl"
printf 'DUPONT\n' > "$TMP/names1.txt"
printf 'fake-binary\n' > "$TMP/fake-surch-api"

PATH="$FAKEBIN3:$PATH" FAKE_BULK_ERRORS=0 DATASET="$TMP/dummy.ndjson" NAMES="$TMP/names1.txt" \
  bash "$BENCH_DIR/insee-bench.sh" failclosed-test "$TMP/insee-ok.out" "http://127.0.0.1:9" 2 >"$TMP/insee-ok.err" 2>&1
check_rc "insee-bench clean run exits 0" 0 $?
check_contains "insee-bench count line" "$TMP/insee-ok.out" 'count=1'

PATH="$FAKEBIN3:$PATH" FAKE_BULK_ERRORS=1 DATASET="$TMP/dummy.ndjson" NAMES="$TMP/names1.txt" \
  bash "$BENCH_DIR/insee-bench.sh" failclosed-test "$TMP/insee-bulk.out" "http://127.0.0.1:9" 2 >"$TMP/insee-bulk.err" 2>&1
check_rc "insee-bench bulk errors exits 1" 1 $?
check_contains "insee-bench bulk errors message" "$TMP/insee-bulk.out" 'bulk ingest reported item errors'

PATH="$FAKEBIN3:$PATH" FAKE_BULK_ERRORS=0 DATASET="$TMP/dummy.ndjson" SURCH_BIN="$TMP/fake-surch-api" \
  bash "$BENCH_DIR/bench.sh" failclosed-test "$TMP/bench-ok.out" "http://127.0.0.1:9" >"$TMP/bench-ok.err" 2>&1
check_rc "bench.sh clean run exits 0" 0 $?
check_contains "bench.sh count line" "$TMP/bench-ok.out" 'count=1'

echo "== deces-backend-load.ts (node test) =="
if node "$TEST_DIR/deces-backend-load-test.mjs" > "$TMP/deces-node.out" 2>&1; then
  ok "deces-backend-load-test.mjs PASS"
else
  bad "deces-backend-load-test.mjs"
  sed 's/^/    /' "$TMP/deces-node.out"
fi

printf '\nfail-closed.sh: %d passed, %d failed\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
