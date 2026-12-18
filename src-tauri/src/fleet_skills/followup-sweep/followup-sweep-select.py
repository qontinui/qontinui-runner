#!/usr/bin/env python3
"""Pure selection and bounding logic for the follow-up sweep (SKILL.md steps 1-4, 7).

No network, no git: the caller reads the follow-ups, the dial levels, the open-PR
paths and the claimed paths, and this decides what each repo's one PR may carry.

    followup-sweep-select.py < input.json            # prints the plan as JSON
    followup-sweep-select.py --bound-lines < hunks.json
    followup-sweep-select.py --attempt <report.json>  # `-` reads stdin

With ``--bound-lines`` it instead reads {"hunks": [[edge_id, changed_lines], ...]}
(ordered, verified) and prints the kept / dropped edge ids under the 400-line bound.

Candidates: a ``size_class`` of ``plan_sized``, or ``small`` with
``size_class_source == "sweep"``, is skipped (reason in ``skipped``); ``trivial``
rows are taken first (whoever set the class: the order ignores
``size_class_source``), then the rest (unclassified, or ``small`` declared by
anything but a sweep), oldest first within each.

input: {"followups": [...open, anchored rows...], "levels": {repo: "off"|"act"|null},
        "open_pr_paths": {repo: [path]}, "claimed_paths": {repo: [path]},
        "repo": optional "owner/name" filter}
A level of null (the dial could not be read) skips the repo, like "off". The repo
filter is this "repo" key, never a flag. A follow-up with no anchors (absent, null or an
empty list) is not batchable and is not reported. One whose ``anchors`` is anything else
but a list of anchors that each name a repo and a path (a number, a string, a dict, an
anchor with a null or empty or non-string repo or path) is not batchable either and is
listed under ``malformed``; under the repo filter, only when it names that repo or no repo.

Every follow-up the selector skips is counted under one of SKILL.md step 7's
report buckets, in ``counts``: per repo ``examined``, ``batch``,
``skipped-for-size-class``, ``skipped-for-collision`` and ``skipped-for-bound``
(the 20-follow-up bound); at the top level ``skipped-multi-repo``,
``skipped-malformed`` and ``repos-skipped-for-dial``. ``--bound-lines`` counts its own bound, the 400
changed lines, as ``skipped-for-bound`` in its ``counts``.

``--attempt <report.json>`` (SKILL.md step 3) reads ONE ``exec-equivalence.py
--json`` report, for one follow-up's hunk, and prints one line:
``<answer>`` or ``<answer> checker_unavailable=<block>:<state>[,...]``.
  keep      every file reads non_executable: the hunk stays in the batch.
  classify  a file reads executable, or unknown for a DURABLE reason
            (``transient: false``): revert the hunk and set ``size_class``.
  retry     every file that is not non_executable reads unknown for a
            TRANSIENT reason (``transient: true``): revert the hunk and leave
            ``size_class`` untouched, so a later sweep tries it again.
The ``checker_unavailable=`` field names each run-level health block that read
unhealthy (``tree_sitter.state``, ``coord.credential.state``,
``code_paths.state``; HEALTHY_STATES below), and ``code_paths.complete:false``
when the oracle reads ``declared`` but the checker dropped a glob it could not
compile: the checker cannot work here right now, so the caller skips the rest
of that repo. In that report ``code_paths_oracle_incomplete``, otherwise a
DURABLE reason, counts as transient, so the hunk it stops on is retried rather
than classified (an executable file or another durable reason still classifies
it). Together the two keep one served glob a coord config fix would repair from
classifying any non-code follow-up out of the sweep.
Exit codes: 0 one answer printed; 2 usage error; 3 the report is unreadable or
malformed (not one JSON document, no file, a verdict outside the three, an
unknown file with no boolean ``transient`` -- a checker that predates the
registry, or a reason it does not classify -- a top-level verdict the files
contradict, a missing health block, or a ``declared`` oracle with no boolean
``code_paths.complete``). Exit 3 prints nothing on stdout, so it
can never read as ``keep``.
"""
from __future__ import annotations

import fnmatch
import json
import sys
from typing import Any, Iterable, Optional

MAX_FOLLOWUPS = 20
MAX_LINES = 400

EXIT_OK, EXIT_USAGE, EXIT_BAD_REPORT = 0, 2, 3

#: SKILL.md step 7's buckets for what the selector decides.
BUCKET_SIZE_CLASS = "skipped-for-size-class"
BUCKET_COLLISION = "skipped-for-collision"
BUCKET_BOUND = "skipped-for-bound"
BUCKET_MULTI_REPO = "skipped-multi-repo"
BUCKET_MALFORMED = "skipped-malformed"
BUCKET_DIAL = "repos-skipped-for-dial"

ATTEMPT_KEEP, ATTEMPT_CLASSIFY, ATTEMPT_RETRY = "keep", "classify", "retry"
NON_EXECUTABLE, EXECUTABLE, UNKNOWN = "non_executable", "executable", "unknown"

#: exec-equivalence.py's run-level health blocks, by their path in the
#: report, and the states in which the checker could do its work. A state
#: outside the set (including one a later checker adds) is unhealthy.
HEALTHY_STATES = {
    ("tree_sitter", "state"): frozenset({"ok", "not_needed"}),
    ("coord", "credential", "state"): frozenset({"proven", "any", "not_needed"}),
    ("code_paths", "state"): frozenset({"declared", "not_needed"}),
}

USAGE = ('usage: followup-sweep-select.py [--bound-lines | --attempt <report.json>] < input.json '
         '(the repo filter is the input\'s "repo" key, not a flag)')


class BadReport(ValueError):
    """The --attempt report is not one exec-equivalence.py --json document."""


def _busy(path: str, busy: Iterable[str]) -> bool:
    """A claim or open-PR entry may be a file, a directory (trailing ``/``) or a glob.
    Globs are ``fnmatchcase`` (``*`` also matches ``/``) and paths are git paths, so
    the match is case-sensitive on every OS: a glob that differs from a path only in
    case does not match it."""
    return any(path == b or fnmatch.fnmatchcase(path, b) or (b.endswith("/") and path.startswith(b))
               for b in busy)


def _named(anchor: object) -> bool:
    """True when the anchor names a repo and a path, both non-empty strings."""
    return isinstance(anchor, dict) and all(
        isinstance(anchor.get(k), str) and anchor[k] for k in ("repo", "path"))


def _repos_named(anchors: object) -> set[str]:
    """The repos a malformed ``anchors`` value still names (any anchor with a non-empty
    string repo; a lone dict is read as one anchor), so the ``"repo"`` filter can scope
    the ``malformed`` list too."""
    if isinstance(anchors, dict):
        anchors = [anchors]
    if not isinstance(anchors, list):
        return set()
    return {a["repo"] for a in anchors
            if isinstance(a, dict) and isinstance(a.get("repo"), str) and a["repo"]}


def size_exclusion(f: dict) -> Optional[str]:
    """Why a follow-up is not a sweep candidate on its size class, or None.

    ``plan_sized`` (whoever declared it) is a plan, not a sweep fix; ``small``
    set by a sweep (``size_class_source == "sweep"``) is a follow-up an earlier
    sweep already tried and reverted. Unclassified rows stay in the pool: the
    sweep classifies on attempt."""
    cls = f.get("size_class")
    if cls == "plan_sized":
        return "size_class plan_sized"
    if cls == "small" and f.get("size_class_source") == "sweep":
        return "size_class small (reclassified by a sweep)"
    return None


def _order_key(f: dict) -> tuple[bool, bool, str]:
    """``trivial`` first (whoever set the class), then everything else; oldest first
    within each group; rows without a timestamp last in their group, in input order."""
    return (f.get("size_class") != "trivial", not f.get("created_at"), f.get("created_at") or "")


def select(followups: list[dict], levels: dict[str, Optional[str]], open_pr_paths: dict[str, list[str]],
           claimed_paths: dict[str, list[str]], only_repo: Optional[str] = None,
           max_followups: int = MAX_FOLLOWUPS) -> dict[str, Any]:
    """Return ``{"repos": {repo: {"batch": [edge_id], "skipped": {edge_id: reason},
    "counts": {bucket: n}}}, "repo_skips": {repo: reason}, "multi_repo": [edge_id],
    "malformed": [edge_id], "counts": {bucket: n}}``. One entry per repo = one PR.
    ``malformed`` lists the follow-ups dropped because their anchors are not a list of
    anchors that each name a repo and a path."""
    out: dict[str, Any] = {"repos": {}, "repo_skips": {}, "multi_repo": [], "malformed": [], "counts": {}}
    by_repo: dict[str, list[dict]] = {}
    for f in followups:
        anchors = f.get("anchors")
        if anchors is None or anchors == []:
            continue  # no anchors: nothing to batch
        if not isinstance(anchors, list) or not all(_named(a) for a in anchors):
            named = _repos_named(anchors)
            if not only_repo or not named or only_repo in named:
                out["malformed"].append(f["edge_id"])  # not batchable, and not silently lost
            continue
        repos = {a["repo"] for a in anchors}
        if len(repos) > 1:
            if not only_repo or only_repo in repos:
                out["multi_repo"].append(f["edge_id"])  # not batchable
            continue
        repo = next(iter(repos))
        if only_repo and repo != only_repo:
            continue
        by_repo.setdefault(repo, []).append(f)
    for repo in sorted(by_repo):
        level = levels.get(repo)
        if level != "act":
            out["repo_skips"][repo] = "dial unreadable" if level is None else f"dial {level}"
            continue
        busy = sorted(set(open_pr_paths.get(repo, [])) | set(claimed_paths.get(repo, [])))
        batch: list[str] = []
        skipped: dict[str, str] = {}
        counts = {"examined": len(by_repo[repo]), "batch": 0, BUCKET_SIZE_CLASS: 0, BUCKET_COLLISION: 0,
                  BUCKET_BOUND: 0}
        # trivial first, then the rest; oldest first within each (sort is stable)
        for f in sorted(by_repo[repo], key=_order_key):
            excluded = size_exclusion(f)
            if excluded:
                skipped[f["edge_id"]] = excluded
                counts[BUCKET_SIZE_CLASS] += 1
                continue
            hit = sorted({a["path"] for a in f["anchors"] if _busy(a["path"], busy)})
            if hit:
                skipped[f["edge_id"]] = "collision: " + ", ".join(hit)
                counts[BUCKET_COLLISION] += 1
            elif len(batch) >= max_followups:
                skipped[f["edge_id"]] = "over the per-PR follow-up bound"
                counts[BUCKET_BOUND] += 1
            else:
                batch.append(f["edge_id"])
        counts["batch"] = len(batch)
        out["repos"][repo] = {"batch": batch, "skipped": skipped, "counts": counts}
    out["counts"] = {BUCKET_MULTI_REPO: len(out["multi_repo"]), BUCKET_MALFORMED: len(out["malformed"]),
                     BUCKET_DIAL: len(out["repo_skips"])}
    return out


def bound_lines(hunks: list[tuple[str, int]], max_lines: int = MAX_LINES) -> tuple[list[str], list[str]]:
    """``hunks``: ordered ``[(edge_id, changed_lines)]`` of verified fixes. Keep the
    longest prefix whose total stays within ``max_lines``; the rest stay open.
    Returns ``(kept_edge_ids, dropped_edge_ids)``."""
    kept: list[str] = []
    dropped: list[str] = []
    total = 0
    for edge_id, n in hunks:
        if not dropped and total + n <= max_lines:
            kept.append(edge_id)
            total += n
        else:
            dropped.append(edge_id)
    return kept, dropped


def _health_state(report: dict, path: tuple[str, ...]) -> str:
    """The state string at ``path`` in the report; BadReport when the block is absent."""
    node: Any = report
    for key in path:
        if not isinstance(node, dict) or key not in node:
            raise BadReport("the report carries no %s block" % ".".join(path))
        node = node[key]
    if not isinstance(node, str):
        raise BadReport("%s is not a string" % ".".join(path))
    return node


def attempt(report: Any) -> tuple[str, list[str]]:
    """``(answer, unhealthy)`` for one hunk's ``exec-equivalence.py --json``
    report: the answer is keep | classify | retry (module docstring), and
    ``unhealthy`` lists ``<block>:<state>`` for each run-level health block
    outside HEALTHY_STATES. Raises BadReport for anything that is not one
    complete report, so no malformed input reaches an answer."""
    if not isinstance(report, dict):
        raise BadReport("the report is not a JSON object")
    files = report.get("files")
    if not isinstance(files, list) or not files:
        raise BadReport("the report names no changed file, so no hunk was judged")
    # A declared oracle that dropped a served glob: its unknowns are the coord
    # config fault, which a fix repairs, so for THIS report they are transient.
    incomplete_oracle = False
    if _health_state(report, ("code_paths", "state")) == "declared":
        complete = report["code_paths"].get("complete")
        if not isinstance(complete, bool):
            raise BadReport("code_paths reads declared with no boolean complete (%r)" % (complete,))
        incomplete_oracle = not complete
    executable = durable = transient = 0
    for i, f in enumerate(files):
        if not isinstance(f, dict):
            raise BadReport("files[%d] is not an object" % i)
        verdict = f.get("verdict")
        if verdict == EXECUTABLE:
            executable += 1
        elif verdict == UNKNOWN:
            flag = f.get("transient")
            if not isinstance(flag, bool):
                raise BadReport("files[%d] (%s) reads unknown with no boolean transient (%r): a checker "
                                "that predates the reason registry, or a reason it does not classify"
                                % (i, f.get("path"), f.get("reason")))
            if flag or (incomplete_oracle and f.get("reason") == "code_paths_oracle_incomplete"):
                transient += 1
            else:
                durable += 1
        elif verdict != NON_EXECUTABLE:
            raise BadReport("files[%d] has verdict %r, not one of the three" % (i, verdict))
    worst = EXECUTABLE if executable else UNKNOWN if (durable or transient) else NON_EXECUTABLE
    if report.get("verdict") != worst:
        raise BadReport("the top-level verdict %r contradicts its files (%s)" % (report.get("verdict"), worst))
    unhealthy = []
    for path, healthy in HEALTHY_STATES.items():
        state = _health_state(report, path)
        if state not in healthy:
            unhealthy.append("%s:%s" % (".".join(path), state))
    if incomplete_oracle:   # a served glob was dropped: the oracle is incomplete on every non-code path
        unhealthy.append("code_paths.complete:false")
    if executable or durable:
        return ATTEMPT_CLASSIFY, unhealthy
    if transient:
        return ATTEMPT_RETRY, unhealthy
    return ATTEMPT_KEEP, unhealthy


def _read_report(path: str) -> Any:
    """The parsed report at ``path`` (``-`` for stdin); BadReport when it cannot be read."""
    try:
        if path == "-":
            raw = sys.stdin.buffer.read()
        else:
            with open(path, "rb") as fh:
                raw = fh.read()
    except OSError as exc:
        raise BadReport("cannot read %s: %s" % (path, exc)) from exc
    try:
        return json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, ValueError) as exc:
        raise BadReport("%s is not one JSON document: %s" % (path, exc)) from exc


def main(argv: list[str]) -> int:
    if argv[:1] == ["--attempt"]:
        if len(argv) != 2 or not argv[1]:
            print(USAGE, file=sys.stderr)
            return EXIT_USAGE
        try:
            answer, unhealthy = attempt(_read_report(argv[1]))
        except BadReport as exc:
            print("followup-sweep-select: --attempt: %s -- no answer" % exc, file=sys.stderr)
            return EXIT_BAD_REPORT
        print(answer + (" checker_unavailable=" + ",".join(unhealthy) if unhealthy else ""))
        return EXIT_OK
    if argv not in ([], ["--bound-lines"]):
        print(USAGE, file=sys.stderr)
        return EXIT_USAGE
    d = json.load(sys.stdin)
    if argv == ["--bound-lines"]:  # stdin: {"hunks": [[edge_id, changed_lines], ...]}
        kept, dropped = bound_lines([tuple(h) for h in d["hunks"]])
        json.dump({"kept": kept, "dropped": dropped, "counts": {"kept": len(kept), BUCKET_BOUND: len(dropped)}},
                  sys.stdout)
        print()
        return EXIT_OK
    json.dump(select(d["followups"], d.get("levels", {}), d.get("open_pr_paths", {}),
                     d.get("claimed_paths", {}), d.get("repo")), sys.stdout, indent=1)
    print()
    return EXIT_OK


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
