#!/usr/bin/env python3
"""Print the slowest tests from one nextest JUnit report, as Markdown.

Used by `.github/workflows/test-timings.yml` (plan
2026-12-02-runner-ci-duration, Phase 8a). MEASURES and writes nothing but its
own output: it is not an ingest and never posts anywhere.

For each of the top-N tests by wall time it also names the source file the
test is defined in (best effort, see `locate`) and whether that FILE calls
`env_lock(` (`src-tauri/src/ambient.rs`). That is a file-level grep, not a
proof that the test itself holds the lock: a `yes` says "look here", a `no`
says the file never takes it.

Usage:
  test-timings-summary.py --junit <junit.xml> --label <os> [--top 50] [--repo-root .]
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
import xml.etree.ElementTree as ET
from pathlib import Path


def read_cases(junit: Path) -> list[dict]:
    root = ET.parse(junit).getroot()
    cases = []
    for tc in root.iter("testcase"):
        raw = tc.get("time")
        try:
            secs = float(raw) if raw is not None else None
        except ValueError:
            secs = None
        if secs is None:
            # A case with no readable time is UNKNOWN, not zero: count it
            # separately rather than ranking it at the bottom.
            secs = -1.0
        if tc.find("failure") is not None or tc.find("error") is not None:
            outcome = "fail"
        elif tc.find("skipped") is not None:
            outcome = "skip"
        else:
            outcome = "pass"
        cases.append(
            {
                "binary": tc.get("classname", ""),
                "name": tc.get("name", ""),
                "secs": secs,
                "outcome": outcome,
            }
        )
    return cases


def env_lock_files(repo_root: Path) -> set[str]:
    proc = subprocess.run(
        ["git", "grep", "-l", "-F", "env_lock(", "--", "*.rs"],
        cwd=repo_root,
        capture_output=True,
        text=True,
    )
    # git grep exits 1 on "no match"; anything else is a real failure.
    if proc.returncode not in (0, 1):
        raise RuntimeError(f"git grep failed: {proc.stderr.strip()}")
    return {line for line in proc.stdout.splitlines() if line}


def locate(name: str, binary: str, repo_root: Path, cache: dict) -> str:
    """Best-effort source file for a test.

    The test's leaf fn name is grepped for (`fn <leaf>(`), and among several
    hits the file whose path best matches the test's module path wins. An
    integration-test binary (`<package>::<target>`, target not `bin/...`)
    prefers `tests/<target>.rs`. Returns `?` when nothing matches.
    """
    leaf = name.rsplit("::", 1)[-1]
    # Generated names of the `foo - bar` shape keep the leading identifier only.
    # (A `foo::case_1` parameterised name locates by its leaf `case_1`, which
    # finds nothing and reads `?`; no such macro crate is a dependency today.)
    m = re.match(r"[A-Za-z_][A-Za-z0-9_]*", leaf)
    if not m:
        return "?"
    leaf = m.group(0)
    if leaf not in cache:
        proc = subprocess.run(
            ["git", "grep", "-l", "-E", rf"fn\s+{leaf}\s*[(<]", "--", "*.rs"],
            cwd=repo_root,
            capture_output=True,
            text=True,
        )
        cache[leaf] = [line for line in proc.stdout.splitlines() if line]
    hits = cache[leaf]
    if not hits:
        return "?"
    if len(hits) == 1:
        return hits[0]
    modules = [seg for seg in name.split("::")[:-1] if seg not in ("tests", "test")]
    target = binary.split("::", 1)[1] if "::" in binary else ""

    def score(path: str) -> int:
        s = 0
        parts = re.split(r"[/.]", path)
        for seg in modules:
            if seg in parts:
                s += 2
        if target and not target.startswith("bin/") and path.endswith(f"tests/{target}.rs"):
            s += 10
        return s

    return max(hits, key=score)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--junit", required=True, type=Path)
    ap.add_argument("--label", required=True)
    ap.add_argument("--top", type=int, default=50)
    ap.add_argument("--repo-root", type=Path, default=Path("."))
    args = ap.parse_args()

    if not args.junit.is_file():
        print(f"### Test timings ({args.label})\n")
        print(f"No JUnit report at `{args.junit}`: UNKNOWN, not an empty suite.")
        return 1

    cases = read_cases(args.junit)
    timed = [c for c in cases if c["secs"] >= 0]
    untimed = len(cases) - len(timed)
    timed.sort(key=lambda c: c["secs"], reverse=True)
    top = timed[: args.top]

    locks = env_lock_files(args.repo_root)
    cache: dict = {}

    total = sum(c["secs"] for c in timed)
    fails = sum(1 for c in cases if c["outcome"] == "fail")
    print(f"### Test timings ({args.label}): top {len(top)} of {len(cases)} tests by wall time\n")
    print(
        f"Sum of per-test wall time: {total:.1f} s over {len(timed)} timed tests "
        f"({untimed} without a readable time; {fails} failed). nextest runs each test "
        "in its own process, so each time includes that process's startup.\n"
    )
    print("| # | secs | outcome | binary | test | file | file calls `env_lock(` |")
    print("|---|---:|---|---|---|---|---|")
    in_lock_files = []
    for i, c in enumerate(top, 1):
        path = locate(c["name"], c["binary"], args.repo_root, cache)
        holds = "?" if path == "?" else ("yes" if path in locks else "no")
        if holds == "yes":
            in_lock_files.append((c, path))
        print(
            f"| {i} | {c['secs']:.3f} | {c['outcome']} | `{c['binary']}` | "
            f"`{c['name']}` | `{path}` | {holds} |"
        )
    print(
        f"\n#### Of the top {len(top)}, {len(in_lock_files)} live in files that call "
        f"`env_lock(` ({len(locks)} such files in the tree)\n"
    )
    for c, path in in_lock_files:
        print(f"- {c['secs']:.3f} s `{c['name']}` (`{path}`)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
