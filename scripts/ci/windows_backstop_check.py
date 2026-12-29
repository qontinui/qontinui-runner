#!/usr/bin/env python3
"""Main-push backstop for the Windows test-leg deferral: flag a candidate escape.

Policy: served `testing` clause
`a-platform-leg-deferral-is-certified-by-its-paired-lanes` ("ESCAPES, THE
LATCH AND THE REVERT") and `finished-criteria`
`an-escaped-red-has-a-culprit-and-an-owner`. Plan: qontinui-dev-notes
plans/2026-12-12-runner-merge-candidates-defer-the-windows-legs-that-already-ran-on-the-pull-request.md
(Phase 2). Runbook: scripts/ci/windows-candidate-deferral.md.

Runs only on a push to `main`, after `test`, `repo-invariants` (the ubuntu
leg's lint half) and `test-windows`. The counterpart below is red when either
Linux job is. It is a
DETECTOR: it decides nothing about any candidate, and it never sets the
latch (a job token cannot write repo variables; the runbook does).

Outcomes (exit code):
  0  the deferred leg passed; or both platforms are red (not a platform-only
     red); or the leg is red and no land in the window was deferred (an
     ordinary red main).
  1  `escape candidate`: the deferred leg is red, its counterpart passed, and
     a land in the window (G, HEAD] carries a manifest that says `defer`.
  1  `escape UNKNOWN`: the deferred leg is red, its counterpart passed, and
     the window or a manifest could not be read. Fail toward OFF: the runbook
     treats it as an escape until classified.

Python stdlib only, run as `python3 -I`.
"""

from __future__ import annotations

import argparse
import datetime as _dt
import importlib.util
import json
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
RUNBOOK = "scripts/ci/windows-candidate-deferral.md"
SCOPE_JOB = "windows-scope"


def _load_scope():
    # `python3 -I` drops the script directory from sys.path; load by path.
    spec = importlib.util.spec_from_file_location("windows_scope", os.path.join(HERE, "windows_scope.py"))
    mod = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    spec.loader.exec_module(mod)  # type: ignore[union-attr]
    return mod


ws = _load_scope()


def manifest_for(api, repo: str, sha: str) -> dict | None:
    """The windows-deferral-manifest of the candidate run whose tip is `sha`.

    None when no `windows-scope` check run exists on that sha (an
    intermediate commit of a batch, a direct merge, a pre-Phase-1 land).
    Raises GatherError when one exists but cannot be read.
    """
    data = api.get(f"/repos/{repo}/commits/{sha}/check-runs", {"check_name": SCOPE_JOB, "per_page": 100})
    runs = data.get("check_runs") if isinstance(data, dict) else None
    if not isinstance(runs, list):
        raise ws.GatherError(f"check-runs of {sha} unreadable")
    found = None
    for cr in runs:
        anns = api.get(f"/repos/{repo}/check-runs/{cr['id']}/annotations", {"per_page": 100})
        if not isinstance(anns, list):
            raise ws.GatherError(f"annotations of check run {cr['id']} unreadable")
        for a in anns:
            if a.get("title") == ws.MANIFEST_TITLE:
                try:
                    m = json.loads(a.get("message") or "")
                except ValueError as e:
                    raise ws.GatherError(f"manifest on {sha} is not JSON: {e}") from e
                # Several candidate runs can share a tip (a re-push): any
                # `defer` among them counts.
                if found is None or m.get("decision") == "defer":
                    found = m
        if not anns and cr.get("status") == "completed" and cr.get("conclusion") == "success":
            raise ws.GatherError(f"{SCOPE_JOB} on {sha} completed with no manifest")
    return found


def window(api, repo: str, cwd: str, head: str, rules: dict) -> dict:
    """(G, HEAD]: the lands since the last main sha whose deferred legs passed."""
    parent = ws.git(cwd, "rev-parse", f"{head}^1").strip()
    walk = ws.backstop_walk(api, repo, cwd, parent, rules, 0.0, apply_t_max=False, skip_red=True)
    g = walk["g"]
    if not g:
        raise ws.GatherError(f"no Windows-verified main sha before {head}: {walk['suspended']}")
    out = ws.git(cwd, "log", "--first-parent", "--format=%H", f"{g}..{head}")
    return {"g": g, "lands": [s for s in out.split() if s]}


def check(*, api, repo: str, cwd: str, head: str, leg_result: str, counterpart_result: str,
          rules_path: str) -> tuple[int, str, str]:
    """Returns (exit_code, level, message). level: notice|error."""
    if leg_result == "success":
        return 0, "notice", "deferred leg passed on this push"
    if counterpart_result != "success":
        return 0, "notice", (
            f"deferred leg {leg_result}, counterpart {counterpart_result}: not a platform-only red"
        )
    try:
        rules = ws.load_rules(rules_path)
        w = window(api, repo, cwd, head, rules)
        deferred = []
        for sha in w["lands"]:
            m = manifest_for(api, repo, sha)
            if m is not None and m.get("decision") == "defer":
                deferred.append(sha)
    except ws.GatherError as e:
        return 1, "error", (
            f"windows-deferral escape UNKNOWN: {leg_result} test leg with a green counterpart "
            f"on {head}, and the window could not be read ({e}). Treat as an escape until "
            f"classified; runbook {RUNBOOK}"
        )
    if deferred:
        return 1, "error", (
            f"windows-deferral escape candidate: window ({w['g']}, {head}] of {len(w['lands'])} "
            f"lands; deferred lands {', '.join(deferred)}; failing leg {', '.join(rules['deferred_legs'])} "
            f"({leg_result}); runbook {RUNBOOK}"
        )
    return 0, "notice", (
        f"platform-only red on {head} but no land in ({w['g']}, {head}] was deferred: "
        f"an ordinary red main"
    )


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--rules", default=ws.DEFAULT_RULES)
    args = ap.parse_args(argv)
    env = os.environ
    repo = env.get("GITHUB_REPOSITORY", "")
    api = ws.Api(repo, env.get("GITHUB_TOKEN", ""), env.get("GITHUB_API_URL", "https://api.github.com"))
    try:
        head = ws.git(os.getcwd(), "rev-parse", "HEAD").strip()
        code, level, msg = check(
            api=api, repo=repo, cwd=os.getcwd(), head=head,
            leg_result=env.get("LEG_RESULT", ""), counterpart_result=env.get("COUNTERPART_RESULT", ""),
            rules_path=args.rules,
        )
    except Exception as e:  # noqa: BLE001
        code, level, msg = 1, "error", f"windows-deferral escape UNKNOWN: internal error {e!r}; runbook {RUNBOOK}"
    title = "windows-deferral" if level == "notice" else (
        "windows-deferral escape candidate" if "candidate" in msg else "windows-deferral escape UNKNOWN")
    print(f"::{level} title={title}::{ws._escape_workflow_command(msg)}")
    summary = env.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf-8") as f:
            f.write(f"### windows-backstop-check ({_dt.datetime.now(_dt.timezone.utc).isoformat()})\n\n{msg}\n")
    return code


if __name__ == "__main__":
    sys.exit(main())
