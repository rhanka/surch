#!/usr/bin/env bash
# rss-sample.sh — sample the resident set size (RSS) of a process at 1 Hz
# and emit a minimal JSON envelope suitable for the bench_report aggregator.
#
# Usage: rss-sample.sh <pid> <duration_s> <out_json>
#
# Reads /proc/<pid>/status's VmRSS line (kB) once per second for
# <duration_s> seconds. /proc is the only source: the bench-driver image has
# no procps, and busybox `ps` has no `-p`, so there is deliberately no `ps`
# fallback. Captures peak and final samples.
#
# CPU is measured once per window (B1 gate): utime+stime+cutime+cstime from
# /proc/<pid>/stat are read at window start and end, and the delta is the
# CPU seconds consumed by the process and its children over the whole
# concurrent window — never sampled per request or per worker. The window
# must coincide with the load window to be meaningful.
#
# Fail closed: if the pid dies before the window elapses, the JSON is still
# written (peak/final from the last valid sample, "complete":false,
# "pid_died":true, cpu_seconds:null) but the exit code is 2, so the run is
# invalid rather than silently truncated.
#
# JSON schema: surch.bench.rss.v1
#   { "schema": "surch.bench.rss.v1",
#     "pid": <int>, "duration_s": <int>, "samples": <int>,
#     "peak_kb": <int>, "peak_mb": <int>,
#     "final_kb": <int>, "final_mb": <int>,
#     "complete": <bool>, "pid_died": <bool>,
#     "cpu_start_ticks": <int>, "cpu_end_ticks": <int|null>,
#     "cpu_ticks_hz": <int>, "cpu_seconds": <float|null> }
#
# Exit codes:
#   0 = ok, JSON written, window complete
#   2 = no RSS available: /proc is not readable on this host, the pid is not
#       alive / has no VmRSS entry, or the pid died mid-window (JSON written
#       with "complete":false in the mid-window case)
#   1 = argument / IO error

set -u
set -o pipefail
export LC_ALL=C   # cpu_seconds must use '.' as decimal separator in JSON

if [ "$#" -ne 3 ]; then
  printf 'usage: %s <pid> <duration_s> <out_json>\n' "$0" >&2
  exit 1
fi

PID="$1"
DURATION="$2"
OUT="$3"

case "$PID" in
  ''|*[!0-9]*)
    printf 'rss-sample: pid must be a positive integer: %s\n' "$PID" >&2
    exit 1
    ;;
esac

case "$DURATION" in
  ''|*[!0-9]*)
    printf 'rss-sample: duration_s must be a positive integer: %s\n' "$DURATION" >&2
    exit 1
    ;;
esac

if [ "$DURATION" -lt 1 ]; then
  printf 'rss-sample: duration_s must be >= 1 (got %s)\n' "$DURATION" >&2
  exit 1
fi

if [ "$OUT" = "" ]; then
  printf 'rss-sample: out_json must not be empty\n' >&2
  exit 1
fi

# /proc is the only RSS source this image can read. Fail loudly rather than
# write a bogus report when it is not mounted (or hidden by the sandbox).
if [ ! -r /proc/self/status ]; then
  printf 'rss-sample: no readable /proc on this host: cannot read /proc/<pid>/status VmRSS\n' >&2
  exit 2
fi

# Read one RSS sample (in kB). Echoes empty string when the pid is gone.
sample_rss_kb() {
  local pid="$1"
  local value=""

  if [ -r "/proc/$pid/status" ]; then
    value="$(awk '/^VmRSS:/ { print $2; exit }' "/proc/$pid/status" 2>/dev/null || true)"
  fi

  printf '%s' "$value"
}

# Read one CPU tick total (utime+stime+cutime+cstime, overall stat fields
# 14..17) from /proc/<pid>/stat. comm (field 2) may contain spaces or
# parens, so fields are counted after the last ") ". Echoes empty when the
# pid is gone.
sample_cpu_ticks() {
  local pid="$1"
  local line=""

  if [ -r "/proc/$pid/stat" ]; then
    line="$(cat "/proc/$pid/stat" 2>/dev/null || true)"
  fi
  if [ "$line" = "" ]; then
    printf '%s' ""
    return 0
  fi
  printf '%s' "$line" | awk '{
    i = 0
    while ((j = index(substr($0, i + 1), ") ")) > 0) i += j
    if (i == 0) { printf ""; exit }
    n = split(substr($0, i + 2), f, " ")
    # f[1] is overall field 3 (state), so utime/stime/cutime/cstime
    # (overall 14..17) are f[12]..f[15].
    printf "%d", f[12] + f[13] + f[14] + f[15]
  }'
}

cpu_ticks_hz="$(getconf CLK_TCK 2>/dev/null || true)"
case "$cpu_ticks_hz" in
  ''|*[!0-9]*|0) cpu_ticks_hz=100 ;;
esac

# Initial sample — used as a liveness check for the pid.
first="$(sample_rss_kb "$PID")"
if [ "$first" = "" ]; then
  printf 'rss-sample: pid %s is not alive or has no RSS info\n' "$PID" >&2
  exit 2
fi

# Window-start CPU reading (once per concurrent window, not per request).
cpu_start_ticks="$(sample_cpu_ticks "$PID")"
if [ "$cpu_start_ticks" = "" ]; then
  printf 'rss-sample: pid %s has no CPU info in /proc/%s/stat\n' "$PID" "$PID" >&2
  exit 2
fi

peak_kb=0
final_kb=0
samples=0

update_with_sample() {
  local value="$1"
  case "$value" in
    ''|*[!0-9]*)
      return 0
      ;;
  esac
  final_kb="$value"
  if [ "$value" -gt "$peak_kb" ]; then
    peak_kb="$value"
  fi
  samples=$((samples + 1))
}

update_with_sample "$first"

# Sample once per second for DURATION seconds total (we already took 1
# sample at t=0, so loop DURATION-1 times with a 1 s sleep between each).
pid_died=false
remaining=$((DURATION - 1))
while [ "$remaining" -gt 0 ]; do
  sleep 1
  value="$(sample_rss_kb "$PID")"
  if [ "$value" = "" ]; then
    # pid gone — stop sampling but keep the last good values. The window
    # is incomplete: JSON is still written below, with complete:false and
    # exit code 2, so the run is rejected instead of passing truncated.
    pid_died=true
    break
  fi
  update_with_sample "$value"
  remaining=$((remaining - 1))
done

# Window-end CPU reading (once). Empty when the pid died mid-window.
cpu_end_ticks=""
cpu_seconds=""
if [ "$pid_died" = "false" ]; then
  cpu_end_ticks="$(sample_cpu_ticks "$PID")"
  if [ "$cpu_end_ticks" = "" ]; then
    pid_died=true
  else
    cpu_seconds="$(awk -v a="$cpu_start_ticks" -v b="$cpu_end_ticks" -v hz="$cpu_ticks_hz" 'BEGIN { printf "%.3f", (b - a) / hz }')"
  fi
fi

complete=false
if [ "$pid_died" = "false" ] && [ "$samples" -eq "$DURATION" ]; then
  complete=true
fi

# Round kB -> MB (integer division by 1024).
peak_mb=$(( peak_kb / 1024 ))
final_mb=$(( final_kb / 1024 ))

# Ensure the output directory exists.
out_dir="$(dirname "$OUT")"
if [ "$out_dir" != "" ] && [ "$out_dir" != "." ]; then
  mkdir -p "$out_dir"
fi

# Write the JSON envelope. Plain printf keeps us dependency-free.
{
  printf '{'
  printf '"schema":"surch.bench.rss.v1",'
  printf '"pid":%s,' "$PID"
  printf '"duration_s":%s,' "$DURATION"
  printf '"samples":%s,' "$samples"
  printf '"peak_kb":%s,' "$peak_kb"
  printf '"peak_mb":%s,' "$peak_mb"
  printf '"final_kb":%s,' "$final_kb"
  printf '"final_mb":%s,' "$final_mb"
  printf '"complete":%s,' "$complete"
  printf '"pid_died":%s,' "$pid_died"
  printf '"cpu_start_ticks":%s,' "$cpu_start_ticks"
  if [ "$cpu_end_ticks" = "" ]; then
    printf '"cpu_end_ticks":null,'
  else
    printf '"cpu_end_ticks":%s,' "$cpu_end_ticks"
  fi
  printf '"cpu_ticks_hz":%s,' "$cpu_ticks_hz"
  if [ "$cpu_seconds" = "" ]; then
    printf '"cpu_seconds":null'
  else
    printf '"cpu_seconds":%s' "$cpu_seconds"
  fi
  printf '}\n'
} > "$OUT"

if [ "$complete" = "true" ]; then
  exit 0
fi
printf 'rss-sample: pid %s died before the %ss window elapsed (samples=%s)\n' "$PID" "$DURATION" "$samples" >&2
exit 2
