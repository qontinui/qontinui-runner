#!/usr/bin/env bash
# Fixture tests for scripts/ci/frontend-tests-cpu.sh. No network.
#
# The one hard rule is ABSENT, NEVER ZERO: a failed read must write `null`,
# because a fabricated 0 pressure reads as an idle host. Each case pins the
# exact notice line. The script must also exit 0 on every input, since its
# step may never fail the job.
#
# Run locally:
#   bash scripts/tests/test_frontend_tests_cpu.sh

set -euo pipefail

tests_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
script="$tests_dir/../ci/frontend-tests-cpu.sh"
bash -n "$script"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
fails=0

check() {
  local name="$1" expected="$2" proc="$3" cg="$4" phase="$5" outcome="${6:-}" got status
  set +e
  got="$(FRONTEND_TESTS_CPU_PROC="$proc" FRONTEND_TESTS_CPU_CGROUP_ROOT="$cg" bash "$script" "$phase" "$outcome" | sed 's/,"nproc":[0-9]*}$/,"nproc":N}/')"
  status=$?
  set -e
  if [ "$status" -ne 0 ] || [ "$got" != "$expected" ]; then
    echo "FAIL $name (exit $status)"
    echo "  expected: $expected"
    echo "  got:      $got"
    fails=$((fails + 1))
  else
    echo "ok   $name"
  fi
}

# 1. Everything readable.
p="$work/full/proc"; c="$work/full/cg"
mkdir -p "$p/pressure" "$p/self" "$c/system.slice/runner.service"
printf 'some avg10=12.50 avg60=8.00 avg300=3.10 total=123456\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n' > "$p/pressure/cpu"
printf '0::/system.slice/runner.service\n' > "$p/self/cgroup"
printf 'usage_usec 1000\nuser_usec 700\nsystem_usec 300\nnr_periods 0\nnr_throttled 0\nthrottled_usec 0\n' > "$c/system.slice/runner.service/cpu.stat"
printf 'some avg10=40.00 avg60=20.00 avg300=5.00 total=999\nfull avg10=30.00 avg60=10.00 avg300=2.00 total=888\n' > "$c/system.slice/runner.service/cpu.pressure"
printf '50\n' > "$c/system.slice/runner.service/cpu.weight"
check "all readable" \
  '::notice title=frontend-tests-cpu::{"phase":"before","vitest_outcome":null,"host_psi_cpu":{"some":{"avg10":12.50,"avg60":8.00,"avg300":3.10,"total_us":123456},"full":{"avg10":0.00,"avg60":0.00,"avg300":0.00,"total_us":0}},"cgroup":{"path":"/system.slice/runner.service","cpu_stat":{"usage_usec":1000,"user_usec":700,"system_usec":300,"nr_periods":0,"nr_throttled":0,"throttled_usec":0},"psi_cpu":{"some":{"avg10":40.00,"avg60":20.00,"avg300":5.00,"total_us":999},"full":{"avg10":30.00,"avg60":10.00,"avg300":2.00,"total_us":888}},"cpu_weight":50},"nproc":N}' \
  "$p" "$c" before

# 2. Nothing readable: every field null, still one line, still exit 0; the
#    vitest outcome passed by the `after` step is carried.
check "nothing readable" \
  '::notice title=frontend-tests-cpu::{"phase":"after","vitest_outcome":"skipped","host_psi_cpu":null,"cgroup":{"path":null,"cpu_stat":null,"psi_cpu":null,"cpu_weight":null},"nproc":N}' \
  "$work/absent/proc" "$work/absent/cg" after skipped

# 3. Host PSI with no `full` line (older kernels), cgroup path resolved but its
#    files absent, and a malformed PSI value nulls only that line.
p="$work/partial/proc"; c="$work/partial/cg"
mkdir -p "$p/pressure" "$p/self" "$c"
printf 'some avg10=1.00 avg60=x avg300=0.00 total=5\n' > "$p/pressure/cpu"
printf '0::/ci.slice/job-1\n' > "$p/self/cgroup"
check "partial reads" \
  '::notice title=frontend-tests-cpu::{"phase":"after","vitest_outcome":null,"host_psi_cpu":{"some":null,"full":null},"cgroup":{"path":"/ci.slice/job-1","cpu_stat":null,"psi_cpu":null,"cpu_weight":null},"nproc":N}' \
  "$p" "$c" after

# 4. cgroup v1 only (no `0::` line): path null, nothing guessed.
p="$work/v1/proc"
mkdir -p "$p/self"
printf '12:cpu,cpuacct:/actions_job\n' > "$p/self/cgroup"
check "cgroup v1 only" \
  '::notice title=frontend-tests-cpu::{"phase":"before","vitest_outcome":null,"host_psi_cpu":null,"cgroup":{"path":null,"cpu_stat":null,"psi_cpu":null,"cpu_weight":null},"nproc":N}' \
  "$p" "$work/v1/cg" before

# 5. An unknown phase is labelled, not refused; an unknown outcome is null.
check "unknown phase" \
  '::notice title=frontend-tests-cpu::{"phase":"unknown","vitest_outcome":null,"host_psi_cpu":null,"cgroup":{"path":null,"cpu_stat":null,"psi_cpu":null,"cpu_weight":null},"nproc":N}' \
  "$work/absent/proc" "$work/absent/cg" bogus not-an-outcome

if [ "$fails" -ne 0 ]; then
  echo "$fails case(s) failed"
  exit 1
fi
echo "all cases passed"
