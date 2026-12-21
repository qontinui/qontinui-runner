#!/usr/bin/env bash
# Print one `mem-heartbeat` line every N seconds (default 30) until killed.
#
# WHY: a hosted `Build Rust tests` step that dies with the machine leaves no
# memory evidence, because every step that would report it (`Report this job's
# resources`, the out-of-memory annotation) runs after it. So the evidence goes
# to the live step log while the build runs:
#   - swap_free_mb near 0       -> the machine ran out of memory AND swap;
#   - swap left, high psi_full  -> it was thrashing, and the runner agent was
#                                  probably starved while rustc paged.
#
# COMPARE THE LAST LINE'S TIMESTAMP WITH THE STEP'S END before reading it. After
# an `exit code 143` death the log runs to the end. After a "lost communication"
# death the stored log stopped 20+ minutes early in the three jobs checked on
# 2026-12-21, so its last line describes an earlier moment, not the death.
# Plan 2026-12-21-runner-ubuntu-test-reruns-fall-to-a-hosted-floor-that-cannot-build-the-test-binary.
#
# USAGE (Linux only; the caller backgrounds it and kills it):
#   bash scripts/ci/mem-heartbeat.sh [interval-seconds] &
#
# On Linux the loop forks nothing after start-up: a forked `sleep` would outlive
# a kill and hold the step's output open. An unreadable field prints `unknown`, never 0.
# PROC_ROOT is for the test.
set -uo pipefail

interval="${1:-30}"
case "$interval" in
  '' | *[!0-9]* | 0*) echo "mem-heartbeat: interval must be a positive integer, got '$interval'" >&2; exit 2 ;;
esac
proc="${PROC_ROOT:-/proc}"

# A descriptor that never delivers a byte: `read -t` on it is a sleep that forks nothing.
exec {never}<> <(:)

while :; do
  avail=unknown swap_free=unknown swap_total=unknown psi=unknown
  while read -r key value _; do
    case "$key" in
      MemAvailable:) avail=$((value / 1024)) ;;
      SwapFree:) swap_free=$((value / 1024)) ;;
      SwapTotal:) swap_total=$((value / 1024)) ;;
    esac
  done 2>/dev/null <"$proc/meminfo"
  while read -r kind avg10 _; do
    [ "$kind" = full ] && psi="${avg10#avg10=}"
  done 2>/dev/null <"$proc/pressure/memory"
  printf 'mem-heartbeat t=%ss mem_available_mb=%s swap_free_mb=%s swap_total_mb=%s psi_full_avg10=%s\n' \
    "$SECONDS" "$avail" "$swap_free" "$swap_total" "$psi"
  # 142 is the timeout this wants. Anything else came back early, so sleep for
  # real rather than spin and flood the log.
  read -r -t "$interval" -u "$never" _
  [ $? -gt 128 ] || sleep "$interval" >/dev/null 2>&1
done
