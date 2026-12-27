#!/usr/bin/env bash
# Proves that q748-restart-stability.sh fails when it must
# (spec/Q748_SCORE_STABILITY.md).
#
# Runs that script, unchanged, once per fault. A stand-in for `curl`, first in
# PATH, passes every request to the real curl and injects one fault during the
# first restart. Each run must end with the expected status and message, and
# leave no server behind. The run without a fault must pass: the stand-in is
# not what makes the others fail.
#
# Meant for CI. The only process signalled is the server started by the script
# under test, once its parent and its binary are checked.
#
# Usage: q748-restart-stability-negative.sh <surch-api binary> <mapping.json>
set -euo pipefail
export LC_ALL=C

usage='usage: q748-restart-stability-negative.sh <surch-api release binary> <mapping.json>'
BIN=$(realpath -e -- "${1:?$usage}")
MAPPING=$(realpath -e -- "${2:?$usage}")
SCRIPT=$(realpath -e -- "$(dirname -- "$0")/q748-restart-stability.sh")
CURL=$(command -v curl)
WORK=$(mktemp -d "${RUNNER_TEMP:-/tmp}/q748-negative.XXXXXX")

mkdir "$WORK/bin"
cat >"$WORK/bin/curl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail

case $Q748_FAULT in
  score | tie-order) target=fuzzy-ties ;;
  missing-page) target=composite-page-2 ;;
  server-killed | unreadable) target=fuzzy-748 ;;
  *) target= ;;
esac
out=
previous=
for argument in "$@"; do
  [ "$previous" != -o ] || out=$argument
  previous=$argument
done
if [ -z "$target" ] || [[ $out != */restart-1/raw/$target.json ]]; then
  exec "$Q748_CURL" "$@"
fi

stop() {
  echo "stand-in curl: $*" >&2
  exit 99
}
runs_the_binary() {
  [ "$(readlink "/proc/$1/exe" 2>/dev/null)" = "$Q748_BIN" ]
}

# The server must be a child of the script under test and run the binary.
pass=${out%/raw/*}
pid=$(cat "${pass%/*}/server.pid")
stat=$(cat "/proc/$pid/stat")
read -r -a fields <<<"${stat##*) }"
[ "${fields[1]}" = "$Q748_SCRIPT_PID" ] || stop "PID $pid is not a child of the script"
runs_the_binary "$pid" || stop "PID $pid does not run $Q748_BIN"

if [ "$Q748_FAULT" = server-killed ]; then
  kill -KILL "$pid"
  tries=100
  while runs_the_binary "$pid"; do
    [ "$tries" -gt 0 ] || stop "PID $pid survives SIGKILL"
    tries=$((tries - 1))
    sleep 0.05
  done
  echo "server PID $pid killed before $target" >"$Q748_MARKER"
  exec "$Q748_CURL" "$@"
fi

"$Q748_CURL" "$@" # prints the HTTP code, read by the script under test
case $Q748_FAULT in
  score)
    # The score of the first hit.
    cp -- "$out" "$Q748_MARKER.before"
    sed -E -i 's/"_score":[0-9.]+/"_score":0.5/' "$out"
    ;;
  tie-order)
    # Exchanges the ids of the last two hits, which have the same score.
    cp -- "$out" "$Q748_MARKER.before"
    sed -E -i 's/(.*"_id":")([^"]*)(".*"_id":")([^"]*)(")/\1\4\3\2\5/' "$out"
    ;;
  missing-page)
    # Page 1 is already recorded, and its after_key already read.
    rm -- "$pass/composite-page-1.json"
    ;;
  unreadable)
    cp -- "$out" "$Q748_MARKER.before"
    head -c 40 -- "$Q748_MARKER.before" >"$out"
    ;;
esac
if [ -e "$Q748_MARKER.before" ] && cmp -s -- "$Q748_MARKER.before" "$out"; then
  stop "$Q748_FAULT changed nothing in $out"
fi
echo "$Q748_FAULT injected at $target, server PID $pid running" >"$Q748_MARKER"
EOF
chmod +x "$WORK/bin/curl"

# PIDs of all the processes that run the binary.
servers() {
  local link pid
  for link in /proc/[0-9]*/exe; do
    if [ "$(readlink "$link" 2>/dev/null)" = "$BIN" ]; then
      pid=${link#/proc/}
      echo "${pid%/exe}"
    fi
  done
}

# run_case <fault> <status> <DIFFERENT lines> <line that must be in the output>
run_case() {
  local fault=$1 want_status=$2 want_different=$3 want_line=$4
  local dir=$WORK/$1 log=$WORK/$1/output.log marker=$WORK/$1/injected
  local status=0 different left problem=
  mkdir "$dir"
  # `exec` keeps the PID: Q748_SCRIPT_PID is the PID of the script under test.
  RESTARTS=2 RUNNER_TEMP=$dir PATH=$WORK/bin:$PATH \
    Q748_FAULT=$fault Q748_MARKER=$marker Q748_CURL=$CURL Q748_BIN=$BIN \
    bash -c 'export Q748_SCRIPT_PID=$$; exec bash "$@"' _ "$SCRIPT" "$BIN" "$MAPPING" \
    >"$log" 2>&1 || status=$?
  left=$(servers)
  different=$(grep -c '^DIFFERENT ' "$log" || true)

  [ "$status" -eq "$want_status" ] || problem+=" [status]"
  [ "$different" -eq "$want_different" ] || problem+=" [DIFFERENT lines]"
  grep -qE -- "$want_line" "$log" || problem+=" [no line matches: $want_line]"
  [ -z "$left" ] || problem+=" [a server is left]"
  [ "$fault" = none ] || [ -s "$marker" ] || problem+=" [no fault injected]"

  echo "== $fault: status $status, expected $want_status; DIFFERENT lines $different, expected $want_different; servers left: ${left:-none}"
  if [ -s "$marker" ]; then
    cat "$marker"
  fi
  if [ -n "$problem" ]; then
    echo "--- full output of $fault"
    cat "$log"
    echo "FAIL: $fault:$problem" >&2
    exit 1
  fi
  grep -E '^(== .*server PID|DIFFERENT|FAIL|[<>] |responses_identical)' "$log"
}

[ -z "$(servers)" ] || { echo "FAIL: $BIN already runs" >&2; exit 1; }
run_case none 0 0 '^responses_identical=true$'
run_case score 1 1 '^DIFFERENT  [0-9a-f]{64}  fuzzy-ties\.json, reference '
run_case tie-order 1 1 '^DIFFERENT  [0-9a-f]{64}  fuzzy-ties\.json, reference '
run_case missing-page 1 1 '^DIFFERENT  list of responses$'
run_case server-killed 1 0 '^FAIL: fuzzy-748: no response$'
# Fails in the middle of a pass: the cleanup has a running server to stop.
run_case unreadable 1 0 '^FAIL: fuzzy-748: expected '
echo "== every fault was detected, and no server is left"
