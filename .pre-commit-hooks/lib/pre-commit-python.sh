#!/usr/bin/env bash
#
# pre-commit-python.sh — which Python can run the pre-commit framework here?
#
# Sourced by the test suites that push through the REAL framework. `python3 -c 'import
# pre_commit'` alone answers no on a machine where pipx or uv keeps pre-commit in an
# environment of its own, and the suites then skipped their framework cases although
# `pre-commit` is on PATH. The first line of that command names its interpreter.

# Print an interpreter that can import pre_commit and return 0, or print nothing and
# return 1.
pre_commit_python() {
    local cand cmd line=""
    if cmd="$(command -v pre-commit 2>/dev/null)" && [ -f "$cmd" ]; then
        # Binary launchers (Windows) have no such line: `tr` drops their NULs.
        line="$(head -c 512 "$cmd" 2>/dev/null | tr -d '\000\r' | head -n 1)"
        case "$line" in '#!'*) line="${line#\#!}" ;; *) line="" ;; esac
    fi
    for cand in python3 python "$line"; do
        [ -n "$cand" ] || continue
        command -v "$cand" >/dev/null 2>&1 || continue
        "$cand" -c 'import pre_commit' >/dev/null 2>&1 || continue
        printf '%s\n' "$cand"
        return 0
    done
    return 1
}
