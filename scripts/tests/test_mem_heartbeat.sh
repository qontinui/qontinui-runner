#!/usr/bin/env bash
# Fixture tests for scripts/ci/mem-heartbeat.sh. Linux only: the script reads
# /proc. No network and no cargo.
set -uo pipefail
script="$(cd "$(dirname "$0")/.." && pwd)/ci/mem-heartbeat.sh"
fx="$(mktemp -d)"
trap 'rm -rf "$fx"' EXIT
fail=0
check() { # <what> <want> <got>
  if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: want '$2', got '$3'"; fail=1; fi
}

mkdir "$fx/pressure"
printf 'MemTotal: 9 kB\nMemAvailable: 2048000 kB\nSwapTotal: 33554432 kB\nSwapFree: 2048 kB\n' >"$fx/meminfo"
printf 'some avg10=1.00 avg60=0.00 total=1\nfull avg10=12.34 avg60=0.00 total=1\n' >"$fx/pressure/memory"

# 3.5 s at a 1 s interval is 4 lines. Allow scheduling slack, never a spin.
out="$(PROC_ROOT="$fx" timeout -k 2 3.5 bash "$script" 1)"
n="$(printf '%s\n' "$out" | wc -l)"
check "waits between lines (got $n)" yes "$([ "$n" -ge 2 ] && [ "$n" -le 5 ] && echo yes || echo no)"
check "reads every field" \
  "mem_available_mb=2000 swap_free_mb=2 swap_total_mb=32768 psi_full_avg10=12.34" \
  "$(printf '%s\n' "$out" | head -n 1 | cut -d' ' -f3-)"

# An unreadable source is `unknown`, never 0.
rm "$fx/pressure/memory" "$fx/meminfo"
check "unreadable is unknown" \
  "mem_available_mb=unknown swap_free_mb=unknown swap_total_mb=unknown psi_full_avg10=unknown" \
  "$(PROC_ROOT="$fx" timeout -k 2 1 bash "$script" 5 2>/dev/null | head -n 1 | cut -d' ' -f3-)"

# Killed by its parent, it leaves nothing holding the step's output open:
# the command substitution returns only when every writer has gone.
SECONDS=0
_="$(PROC_ROOT="$fx" bash "$script" 30 2>/dev/null & pid=$!; sleep 1; kill "$pid")"
check "a kill releases the output (${SECONDS}s)" yes "$([ "$SECONDS" -lt 10 ] && echo yes || echo no)"

for bad in 0 00 abc -5; do
  timeout -k 2 5 bash "$script" "$bad" >/dev/null 2>&1
  check "refuses interval '$bad'" 2 "$?"
done
exit "$fail"
