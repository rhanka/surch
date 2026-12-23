#!/usr/bin/env bash
# lib-pair-validate.sh — validation helpers for run-pair.sh (B1 fail-closed).
#
# Sourced by run-pair.sh; also sourceable by tests. Defines:
#   bench_output_valid <path>
#     Returns 0 iff <path> is an existing, non-empty file containing a
#     "## " report header line (every scripts/bench workload emits one).
#     A bench leg that produced no output, or output without its header,
#     is an invalid run even if the leg exited 0.
#   bench_json_escape <string>
#     Prints <string> escaped for embedding inside a JSON string literal
#     (backslash, quote, and the usual control escapes).

bench_output_valid() {
  local path="${1:-}"
  [ -n "$path" ] || return 1
  [ -f "$path" ] || return 1
  [ -s "$path" ] || return 1
  grep -q '^## ' "$path" 2>/dev/null
}

bench_json_escape() {
  local s="${1:-}"
  s=${s//\\/\\\\}
  s=${s//\"/\\\"}
  s=${s//$'\n'/\\n}
  s=${s//$'\r'/\\r}
  s=${s//$'\t'/\\t}
  printf '%s' "$s"
}
