#!/usr/bin/env bash
# Emit ONE `::notice title=frontend-tests-cpu::{json}` saying how starved the
# host and this job were for CPU at this point of the `frontend-tests` job.
#
# Plan 2026-12-12-runner-light-lane-vitest-job-times-out-and-reddens-whole-candidates,
# Phase 2 (D4). The job runs on a shared light host whose CI slice yields CPU
# to agent sessions by served policy, so a timeout there is either load or a
# slow test. One notice before vitest and one after let a later read tell the
# two apart.
#
# Usage: frontend-tests-cpu.sh <before|after> [<vitest step outcome>]
#
# The outcome (`${{ steps.vitest.outcome }}` on the `after` step) is carried as
# `vitest_outcome`, so an `after` notice emitted when vitest was skipped (lint
# or build failed) is not read as a post-vitest sample. Absent or not one of
# success|failure|cancelled|skipped, it is null.
#
# What it reads, each labelled in the JSON:
#   host_psi_cpu   /proc/pressure/cpu -- HOST-wide pressure (every tenant of
#                  the host, not this job).
#   cgroup.path    this process's cgroup, resolved through /proc/self/cgroup
#                  (the same resolution as ci.yml's memory-budget step).
#   cgroup.cpu_stat  that cgroup's cpu.stat -- THIS job's own usage and
#                  throttling.
#   cgroup.psi_cpu   that cgroup's cpu.pressure, where the kernel exposes it.
#   cgroup.cpu_weight  that cgroup's cpu.weight.
#
# Contract: it ALWAYS exits 0 and always prints exactly one notice line. A
# read that fails writes `null` for that field, never 0 and never a guess
# (absent is not zero: a fabricated 0 pressure would read as an idle host).
# Every read is bounded at 2 s by `timeout`.
#
# Test seams: FRONTEND_TESTS_CPU_PROC (default /proc) and
# FRONTEND_TESTS_CPU_CGROUP_ROOT (default /sys/fs/cgroup).
# Fixture tests: scripts/tests/test_frontend_tests_cpu.sh.

set -u

phase="${1:-}"
case "$phase" in
  before|after) ;;
  *) phase="unknown" ;;
esac

outcome="null"
case "${2:-}" in
  success|failure|cancelled|skipped) outcome="\"$2\"" ;;
esac

proc="${FRONTEND_TESTS_CPU_PROC:-/proc}"
cg_root="${FRONTEND_TESTS_CPU_CGROUP_ROOT:-/sys/fs/cgroup}"

# read_file <path>: contents on stdout, or nothing (and status 1) when the
# file cannot be read within 2 s.
read_file() {
  timeout 2 cat "$1" 2>/dev/null
}

# psi_json <contents>: a PSI file's `some`/`full` lines as
# {"some":{...},"full":{...}}; a line that is absent is null. Values are
# emitted as read (numbers), and a malformed value makes the whole field null.
psi_json() {
  printf '%s\n' "$1" | awk '
    function obj(line,   n, i, kv, out, key, val) {
      n = split(line, f, " ")
      out = ""
      for (i = 2; i <= n; i++) {
        split(f[i], kv, "=")
        key = kv[1]; val = kv[2]
        if (key == "total") key = "total_us"
        if (val !~ /^[0-9]+(\.[0-9]+)?$/) return "null"
        out = out (out == "" ? "" : ",") "\"" key "\":" val
      }
      return out == "" ? "null" : "{" out "}"
    }
    $1 == "some" { some = obj($0) }
    $1 == "full" { full = obj($0) }
    END {
      if (some == "" && full == "") { print "null"; exit }
      printf "{\"some\":%s,\"full\":%s}\n", (some == "" ? "null" : some), (full == "" ? "null" : full)
    }'
}

# stat_json <contents>: a flat `key value` file (cpu.stat) as a JSON object of
# its integer fields; nothing parseable is null.
stat_json() {
  printf '%s\n' "$1" | awk '
    NF == 2 && $1 ~ /^[a-z_]+$/ && $2 ~ /^[0-9]+$/ {
      out = out (out == "" ? "" : ",") "\"" $1 "\":" $2
    }
    END { print (out == "" ? "null" : "{" out "}") }'
}

json_string() {
  # Escape backslash and double quote; cgroup paths carry no control chars.
  local s="${1//\\/\\\\}"
  printf '"%s"' "${s//\"/\\\"}"
}

host_psi="null"
if contents="$(read_file "$proc/pressure/cpu")" && [ -n "$contents" ]; then
  host_psi="$(psi_json "$contents")"
fi

cg_path_json="null"
cg_stat="null"
cg_psi="null"
cg_weight="null"
if self="$(read_file "$proc/self/cgroup")"; then
  rel="$(printf '%s\n' "$self" | sed -n 's/^0:://p' | head -n 1)"
  if [ -n "$rel" ]; then
    cg_path_json="$(json_string "$rel")"
    dir="$cg_root$rel"
    if contents="$(read_file "$dir/cpu.stat")" && [ -n "$contents" ]; then
      cg_stat="$(stat_json "$contents")"
    fi
    if contents="$(read_file "$dir/cpu.pressure")" && [ -n "$contents" ]; then
      cg_psi="$(psi_json "$contents")"
    fi
    if contents="$(read_file "$dir/cpu.weight")"; then
      contents="$(printf '%s' "$contents" | tr -d '[:space:]')"
      case "$contents" in
        ''|*[!0-9]*) ;;
        *) cg_weight="$contents" ;;
      esac
    fi
  fi
fi

nproc_v="null"
if n="$(nproc 2>/dev/null)"; then
  case "$n" in ''|*[!0-9]*) ;; *) nproc_v="$n" ;; esac
fi

printf '::notice title=frontend-tests-cpu::{"phase":"%s","vitest_outcome":%s,"host_psi_cpu":%s,"cgroup":{"path":%s,"cpu_stat":%s,"psi_cpu":%s,"cpu_weight":%s},"nproc":%s}\n' \
  "$phase" "$outcome" "$host_psi" "$cg_path_json" "$cg_stat" "$cg_psi" "$cg_weight" "$nproc_v"
exit 0
