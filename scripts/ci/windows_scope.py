#!/usr/bin/env python3
"""Decide whether a merge candidate may defer `test (windows-latest)`.

Policy: served `testing` clause
`a-platform-leg-deferral-is-certified-by-its-paired-lanes` (operator-ruled
2026-12-12, R19). Plan: qontinui-dev-notes
plans/2026-12-12-runner-merge-candidates-defer-the-windows-legs-that-already-ran-on-the-pull-request.md
(D1-D6).

Two halves, kept apart on purpose:

* GATHER reads git and the GitHub API and writes a RECORD: the event, the
  ref, the merge base, whether HEAD is an open PR's head, the backstop walk
  (clause item 3) and every changed path with the rule ids it matched.
* DECIDE is a pure function of that record. `--replay <manifest>` recomputes
  it from a stored manifest and exits non-zero when the result differs.

Fail toward running: every input that cannot be read answers `run`. The
script ALWAYS exits 0 in its CI mode (a red `windows-scope` row would red the
candidate) and writes `decision=run|defer` to $GITHUB_OUTPUT. In shadow (the
repo variable RUNNER_CI_WINDOWS_CANDIDATE_DEFERRAL not exactly `armed`) the
decision is always `run`; `would_defer` carries what an armed rule would do.

Python stdlib only, run as `python3 -I`.
"""

from __future__ import annotations

import argparse
import datetime as _dt
import hashlib
import json
import os
import re
import subprocess
import sys
import urllib.error
import urllib.parse
import urllib.request

try:  # Python >= 3.11
    import tomllib  # type: ignore[import-not-found]
except ImportError:  # pragma: no cover - a python without tomllib runs the leg
    tomllib = None  # type: ignore[assignment]

SCHEMA_VERSION = 1
CANDIDATE_PREFIXES = (
    "merge-candidate/",
    "merge-candidate-batch/",
    "merge-candidate-spec/",
)
MANIFEST_TITLE = "windows-deferral-manifest"
ARM_VALUE = "armed"
LISTED_PATHS_MAX = 25
REASONS_MAX = 20

HERE = os.path.dirname(os.path.abspath(__file__))
DEFAULT_RULES = os.path.join(HERE, "windows-relevance.toml")


class GatherError(Exception):
    """An input could not be read. The caller answers `run`."""


# --------------------------------------------------------------------------
# Globs and rules
# --------------------------------------------------------------------------


def glob_rx(glob: str) -> re.Pattern[str]:
    """Translate a repo-relative glob to a regex.

    `**/` matches zero or more directories, `**` anything, `*` and `?` stay
    inside one segment. A glob with no `/` matches the basename at any depth.
    """
    anchored_anywhere = "/" not in glob
    out, i = "", 0
    while i < len(glob):
        if glob.startswith("**/", i):
            out += "(?:.*/)?"
            i += 3
        elif glob.startswith("**", i):
            out += ".*"
            i += 2
        elif glob[i] == "*":
            out += "[^/]*"
            i += 1
        elif glob[i] == "?":
            out += "[^/]"
            i += 1
        else:
            out += re.escape(glob[i])
            i += 1
    if anchored_anywhere:
        out = "(?:.*/)?" + out
    return re.compile(out + r"\Z")


def load_rules(path: str) -> dict:
    """Load and validate the rules file. Raises GatherError on any problem."""
    if tomllib is None:
        raise GatherError("python has no tomllib")
    try:
        with open(path, "rb") as f:
            raw = tomllib.load(f)
    except Exception as e:  # noqa: BLE001 - any read failure runs the leg
        raise GatherError(f"rules file unreadable: {e}") from e
    try:
        rules = {
            "deferral_version": str(raw["deferral_version"]),
            "deferred_legs": [str(x) for x in raw["deferred_legs"]],
            "max_files": int(raw["max_files"]),
            "walk_max_shas": int(raw["walk_max_shas"]),
            "t_max_hours": float(raw["t_max_hours"]),
            "r1": [re.compile(p) for p in raw["r1_content"]],
            "windows_only_invariants": [str(x) for x in raw["windows_only_invariant_tests"]],
            "globs": [],
        }
        for table, rule_id in (("r3_platform_scope", "R3"), ("r4_policy_scope", "R4")):
            for n, entry in enumerate(raw[table]):
                for g in entry["globs"]:
                    rules["globs"].append(
                        (f"{rule_id}.{n}", str(entry["reason"]), glob_rx(str(g)))
                    )
    except Exception as e:  # noqa: BLE001
        raise GatherError(f"rules file malformed: {e}") from e
    if not rules["deferred_legs"] or rules["max_files"] < 0 or rules["walk_max_shas"] < 1:
        raise GatherError("rules file has an empty leg list or a bad bound")
    return rules


def rules_version(script_path: str, rules_path: str) -> str:
    """sha256 over the script bytes, a NUL, then the rules bytes."""
    h = hashlib.sha256()
    for i, p in enumerate((script_path, rules_path)):
        if i:
            h.update(b"\0")
        with open(p, "rb") as f:
            h.update(f.read())
    return h.hexdigest()


# --------------------------------------------------------------------------
# git
# --------------------------------------------------------------------------


def git(cwd: str, *args: str) -> str:
    try:
        r = subprocess.run(
            ["git", "-c", "core.quotePath=false", *args],
            cwd=cwd,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=120,
        )
    except (OSError, subprocess.TimeoutExpired) as e:
        raise GatherError(f"git {' '.join(args)}: {e}") from e
    if r.returncode != 0:
        raise GatherError(f"git {' '.join(args)} exited {r.returncode}: {r.stderr.strip()[:200]}")
    return r.stdout


def read_blob(cwd: str, rev: str, path: str) -> str | None:
    """File text at `rev`, or None when the path does not exist there.

    Raises GatherError when existence cannot be established.
    """
    # Existence from the TREE (always local, even on a blob:none clone);
    # a lazy blob fetch that fails then raises instead of reading "absent".
    listed = git(cwd, "ls-tree", "-z", "--name-only", rev, "--", path)
    if path not in listed.split("\0"):
        return None
    return git(cwd, "show", f"{rev}:{path}")


# --------------------------------------------------------------------------
# Path classification (evidence extraction; recorded in the manifest)
# --------------------------------------------------------------------------

_ATTR_LINE = re.compile(r"^\s*#\s*!?\s*\[")


_CFG_OPEN = re.compile(r"\bcfg(_attr)?\s*!?\s*\(")
_PLATFORM_WORD = re.compile(r"\b(windows|unix|target_os|target_family|target_env)\b")


def platform_cfg(text: str) -> bool:
    """Does any cfg(...) / cfg_attr(...) / cfg!(...) name a platform?

    Reads each predicate to its BALANCED closing paren, so a predicate that
    rustfmt wrapped over several lines counts, and a word after the
    predicate (a comment) does not.
    """
    for m in _CFG_OPEN.finditer(text):
        depth, i = 1, m.end()
        while i < len(text) and depth:
            c = text[i]
            if c == "(":
                depth += 1
            elif c == ")":
                depth -= 1
            i += 1
        if _PLATFORM_WORD.search(text[m.end():i]):
            return True
    return False


def r1_hits(text: str, rules: dict) -> bool:
    return platform_cfg(text) or any(p.search(text) for p in rules["r1"])


def _module_decl_gated(decl_text: str, name: str) -> bool | None:
    """Is `mod <name>` declared under a platform cfg in `decl_text`?

    True: gated. False: declared, not gated. None: no declaration found.
    """
    lines = decl_text.splitlines()
    decl = re.compile(r"^\s*(pub(\([^)]*\))?\s+)?mod\s+" + re.escape(name) + r"\s*[;{]")
    found = False
    for i, line in enumerate(lines):
        if not decl.search(line):
            continue
        found = True
        # The attribute block above the declaration: every line back to the
        # end of the previous item (a line ending `;`, `}` or `{`), joined and
        # whitespace-collapsed, so a rustfmt-wrapped cfg is read whole.
        j = i - 1
        block = []
        while j >= 0:
            s = lines[j].strip()
            if s.startswith("//"):
                j -= 1
                continue
            code = s.split("//", 1)[0].rstrip()  # drop a trailing comment
            if code.endswith((";", "}", "{")) and not _ATTR_LINE.match(code):
                break
            block.append(code)
            j -= 1
        if platform_cfg(" ".join(reversed(block))):
            return True
        # A declaration inside an open `cfg_if!` block is platform-gated.
        before = "\n".join(lines[:i])
        at = before.rfind("cfg_if!")
        if at >= 0 and before.count("{", at) > before.count("}", at):
            return True
    return False if found else None


def _decl_files(path: str) -> tuple[str, list[str]] | None:
    """For a module file, its module name and the files that may declare it.

    Returns None at a crate root (nothing declares it).
    """
    parts = path.split("/")
    if "src" not in parts:
        return None
    src_i = len(parts) - 1 - parts[::-1].index("src")
    src_dir = "/".join(parts[: src_i + 1])
    rel = parts[src_i + 1 :]
    if not rel:
        return None
    fname = rel[-1]
    if len(rel) == 1 and fname in ("lib.rs", "main.rs"):
        return None
    if len(rel) == 2 and rel[0] == "bin":
        return None  # src/bin/x.rs is its own crate root
    if fname == "mod.rs":
        if len(rel) < 2:
            return None
        name = rel[-2]
        parent_rel = rel[:-2]
    else:
        name = fname[:-3]
        parent_rel = rel[:-1]
    if not parent_rel:
        cands = [f"{src_dir}/lib.rs", f"{src_dir}/main.rs"]
    else:
        pdir = "/".join([src_dir, *parent_rel])
        cands = [f"{pdir}.rs", f"{pdir}/mod.rs"]
    return name, cands


def r2_gated(path: str, rev: str, cwd: str) -> bool:
    """Is this .rs file inside a module subtree gated by a platform cfg at `rev`?

    A module whose declaration cannot be found counts as gated (run).
    """
    current = path
    for _ in range(32):
        d = _decl_files(current)
        if d is None:
            return False
        name, cands = d
        verdict: bool | None = None
        decl_file = None
        for c in cands:
            text = read_blob(cwd, rev, c)
            if text is None:
                continue
            v = _module_decl_gated(text, name)
            if v is None:
                continue
            decl_file = c
            verdict = v
            if v:
                return True
        if verdict is None:
            return True  # undeclared or #[path]-routed: cannot prove ungated
        current = decl_file  # type: ignore[assignment]
    return True


def classify_path(path: str, rules: dict, cwd: str, ends: tuple[str, str]) -> list[str]:
    """Rule ids this changed path matches. Raises GatherError when unreadable."""
    hits = [rid for rid, _reason, rx in rules["globs"] if rx.match(path)]
    if path.endswith(".rs"):
        present = False
        r1, r2 = False, False
        for rev in ends:
            text = read_blob(cwd, rev, path)
            if text is None:
                continue
            present = True
            if r1_hits(text, rules):
                r1 = True
            if r2_gated(path, rev, cwd):
                r2 = True
        if not present:
            raise GatherError(f"{path} exists at neither end")
        if r1:
            hits.append("R1")
        if r2:
            hits.append("R2")
    return sorted(set(hits))


# --------------------------------------------------------------------------
# GitHub API
# --------------------------------------------------------------------------


class Api:
    """Minimal GitHub REST reader. Any failure raises GatherError."""

    def __init__(self, repo: str, token: str, base: str = "https://api.github.com"):
        self.repo = repo
        self.token = token
        self.base = base.rstrip("/")
        self.calls = 0

    def get(self, path: str, params: dict | None = None):
        url = f"{self.base}{path}"
        if params:
            url += "?" + urllib.parse.urlencode(params)
        req = urllib.request.Request(url)
        req.add_header("Accept", "application/vnd.github+json")
        req.add_header("X-GitHub-Api-Version", "2022-11-28")
        if self.token:
            req.add_header("Authorization", f"Bearer {self.token}")
        self.calls += 1
        try:
            with urllib.request.urlopen(req, timeout=20) as resp:
                return json.loads(resp.read().decode("utf-8"))
        except (urllib.error.URLError, OSError, ValueError) as e:
            raise GatherError(f"GET {path}: {e}") from e


def open_pr_for_head(api, repo: str, sha: str) -> bool:
    pulls = api.get(f"/repos/{repo}/commits/{sha}/pulls", {"per_page": 100})
    if not isinstance(pulls, list):
        raise GatherError("commits/{sha}/pulls did not return a list")
    return any(
        p.get("state") == "open" and (p.get("head") or {}).get("sha") == sha for p in pulls
    )


def main_push_runs(api, repo: str) -> dict:
    """head_sha -> every push-event ci.yml run on main for it (newest first).

    A re-pushed sha has several runs; a red in ANY of them counts.
    """
    data = api.get(
        f"/repos/{repo}/actions/workflows/ci.yml/runs",
        {"branch": "main", "event": "push", "per_page": 100},
    )
    runs = data.get("workflow_runs") if isinstance(data, dict) else None
    if not isinstance(runs, list):
        raise GatherError("workflow runs list unreadable")
    out: dict = {}
    for r in runs:  # newest first
        sha = r.get("head_sha")
        if sha:
            out.setdefault(sha, []).append(r)
    return out


def run_jobs(api, repo: str, run_id: int) -> list:
    """Every attempt's jobs (`filter=all`): a re-run never hides a failure."""
    jobs: list = []
    for page in range(1, 6):
        data = api.get(
            f"/repos/{repo}/actions/runs/{run_id}/jobs",
            {"filter": "all", "per_page": 100, "page": page},
        )
        got = data.get("jobs") if isinstance(data, dict) else None
        if not isinstance(got, list):
            raise GatherError(f"jobs of run {run_id} unreadable")
        jobs.extend(got)
        if len(got) < 100:
            break
    total = data.get("total_count")
    if isinstance(total, int) and total > len(jobs):
        raise GatherError(f"jobs of run {run_id} truncated: read {len(jobs)} of {total}")
    return jobs


def backstop_walk(
    api, repo: str, cwd: str, start: str, rules: dict, now: float, *, apply_t_max: bool = True,
    skip_red: bool = False,
) -> dict:
    """Clause item 3 health walk over `start`'s first-parent ancestors.

    Returns {"g": sha|None, "walked": [...], "suspended": reason|None}. A
    sha is G when every deferred leg concluded `success` on every attempt of
    every main push run of that sha (one page of the newest 100 runs). Any completed non-success verdict suspends. A sha with no
    verdict older than T_max suspends (when apply_t_max). With skip_red
    (the backstop check's window), a red sha is walked past instead: the
    answer is then the newest sha whose deferred legs all passed. Raises
    GatherError on unreadable input.
    """
    out = git(cwd, "log", "--first-parent", f"-n{rules['walk_max_shas']}", "--format=%H %ct", start)
    shas = [ln.split() for ln in out.splitlines() if ln.strip()]
    runs = main_push_runs(api, repo)
    legs = rules["deferred_legs"]
    t_max = rules["t_max_hours"] * 3600.0
    walked = []
    for sha, ct in shas:
        row = {"sha": sha, "committed_at": int(ct), "verdicts": {}}
        walked.append(row)
        sha_runs = runs.get(sha) or []
        if sha_runs:
            jobs = []
            for run in sha_runs:
                jobs.extend(run_jobs(api, repo, run["id"]))
            row["run_ids"] = [run["id"] for run in sha_runs]
            verdicts = {}
            for leg in legs:
                # Clause item 3: a push whose leg ended in anything but
                # `success` suspends until a LATER push passes, so any
                # completed non-success attempt of this push wins over a
                # passing re-run of the same push.
                attempts = [j for j in jobs if j.get("name") == leg]
                done = [j.get("conclusion") for j in attempts if j.get("status") == "completed"]
                if any(c != "success" for c in done):
                    verdicts[leg] = next(c for c in done if c != "success")
                elif done and len(done) == len(attempts):
                    verdicts[leg] = "success"
                else:
                    verdicts[leg] = None
            row["verdicts"] = verdicts
            bad = {leg: c for leg, c in verdicts.items() if c is not None and c != "success"}
            if bad and skip_red:
                continue
            if bad:
                leg, c = sorted(bad.items())[0]
                return {"g": None, "walked": walked,
                        "suspended": f"backstop suspended at {sha}: {leg} concluded {c}"}
            if all(c == "success" for c in verdicts.values()):
                return {"g": sha, "walked": walked, "suspended": None}
        if apply_t_max and now - int(ct) > t_max:
            return {"g": None, "walked": walked,
                    "suspended": f"no deferred-leg verdict past T_max at {sha}"}
    return {"g": None, "walked": walked,
            "suspended": f"no Windows-verified sha within {len(shas)} first-parent shas"}


# --------------------------------------------------------------------------
# The record and the pure decision
# --------------------------------------------------------------------------


def is_candidate_push(event: str, ref: str) -> bool:
    name = ref[len("refs/heads/") :] if ref.startswith("refs/heads/") else ref
    return event == "push" and name.startswith(CANDIDATE_PREFIXES)


def decide(record: dict) -> dict:
    """Pure function of the record. Never reads git, the API or the clock."""
    reasons: list[str] = []

    def run(reason: str) -> dict:
        return {"would_defer": False, "decision": "run", "reasons": [reason]}

    if not is_candidate_push(record.get("event", ""), record.get("ref", "")):
        return run("not a merge-candidate push")
    if record.get("rules_error"):
        return run(f"rules: {record['rules_error']}")
    if record.get("gather_error"):
        return run(f"unreadable input: {record['gather_error']}")
    if not record.get("base"):
        return run("no merge-base with origin/main")
    inv = record.get("windows_only_invariants")
    if not isinstance(inv, list):
        return run("windows-only invariant list unanswered")
    if inv:
        return run(f"policy-named invariant runs only on the leg: {', '.join(inv)}")
    pr = record.get("pr_head_open")
    if pr is not False:
        return run("HEAD is an open pull request's head" if pr else "PR-head guard unanswered")
    health = record.get("health") or {}
    if not health.get("g"):
        return run(health.get("suspended") or "backstop health unanswered")
    walk = record.get("backstop") or {}
    if not walk.get("g"):
        return run(walk.get("suspended") or "backstop walk unanswered")
    diff = record.get("diff")
    if not isinstance(diff, dict) or not isinstance(diff.get("count"), int):
        return run("difference set unanswered")
    max_files = record.get("max_files")
    if not isinstance(max_files, int):
        return run("max_files unanswered")
    if diff["count"] > max_files:
        return run(f"R5: {diff['count']} files in G..HEAD (more than {max_files})")
    paths = diff.get("paths")
    if not isinstance(paths, list) or len(paths) != diff["count"]:
        return run("difference set paths not recorded")
    for p in paths:
        if p.get("rules"):
            reasons.append(f"{p['path']}: {','.join(p['rules'])}")
    if reasons:
        return {"would_defer": False, "decision": "run", "reasons": reasons[:REASONS_MAX]}
    armed = record.get("mode") == ARM_VALUE
    return {
        "would_defer": True,
        "decision": "defer" if armed else "run",
        "reasons": ["no listed path in G..HEAD" + ("" if armed else "; shadow (not armed)")],
    }


def gather(
    *, cwd: str, event: str, ref: str, repo: str, mode: str, api, rules_path: str,
    script_path: str, now: float,
) -> dict:
    """Build the record. Never raises: an unreadable input is recorded."""
    record: dict = {
        "schema": SCHEMA_VERSION,
        "event": event,
        "ref": ref,
        "mode": mode,
        "repo": repo,
    }
    try:
        record["head"] = git(cwd, "rev-parse", "HEAD").strip()
    except GatherError as e:
        record["gather_error"] = str(e)
        return record
    if not is_candidate_push(event, ref):
        return record
    try:
        rules = load_rules(rules_path)
        record["rules_version"] = rules_version(script_path, rules_path)
        record["deferral_version"] = rules["deferral_version"]
        record["deferred_legs"] = rules["deferred_legs"]
        record["max_files"] = rules["max_files"]
        record["windows_only_invariants"] = rules["windows_only_invariants"]
    except (GatherError, OSError) as e:
        record["rules_error"] = str(e)
        return record
    try:
        record["base"] = git(cwd, "merge-base", "HEAD", "refs/remotes/origin/main").strip()
    except GatherError as e:
        record["base"] = None
        record["gather_error"] = str(e)
        return record
    try:
        record["pr_head_open"] = open_pr_for_head(api, repo, record["head"])
        if record["pr_head_open"]:
            return record
        # Health (clause item 3) is read from the CURRENT tip of main, so a
        # red push newer than the candidate's base still suspends.
        tip = git(cwd, "rev-parse", "refs/remotes/origin/main").strip()
        record["main_tip"] = tip
        record["health"] = backstop_walk(api, repo, cwd, tip, rules, now)
        if not record["health"]["g"]:
            return record
        # G for the difference set must be an ancestor of HEAD: walk from B.
        if tip == record["base"]:
            record["backstop"] = record["health"]
        else:
            record["backstop"] = backstop_walk(api, repo, cwd, record["base"], rules, now)
        g = record["backstop"]["g"]
        if not g:
            return record
        names = git(cwd, "diff", "-z", "--name-only", "--no-renames", g, "HEAD").split("\0")
        names = sorted(n for n in names if n.strip())
        digest = hashlib.sha256("\n".join(names).encode("utf-8")).hexdigest()
        diff: dict = {"count": len(names), "sha256": digest}
        if len(names) > rules["max_files"]:
            diff["listed"] = names[:LISTED_PATHS_MAX]
        else:
            diff["paths"] = [
                {"path": n, "rules": classify_path(n, rules, cwd, (g, "HEAD"))} for n in names
            ]
        record["diff"] = diff
    except GatherError as e:
        record["gather_error"] = str(e)
    finally:
        record["api_calls"] = getattr(api, "calls", None)
    return record


# --------------------------------------------------------------------------
# Output
# --------------------------------------------------------------------------


def manifest(record: dict, decision: dict) -> dict:
    return {
        "schema": SCHEMA_VERSION,
        "kind": MANIFEST_TITLE,
        "record": record,
        "would_defer": decision["would_defer"],
        "decision": decision["decision"],
        "reasons": decision["reasons"],
    }


def _escape_workflow_command(s: str) -> str:
    return s.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")


def emit(m: dict, env: dict) -> None:
    line = json.dumps(m, sort_keys=True, separators=(",", ":"))
    print(f"::notice title={MANIFEST_TITLE}::{_escape_workflow_command(line)}")
    out = env.get("GITHUB_OUTPUT")
    if out:
        with open(out, "a", encoding="utf-8") as f:
            f.write(f"decision={m['decision']}\n")
            f.write(f"would_defer={'true' if m['would_defer'] else 'false'}\n")
    summary = env.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf-8") as f:
            f.write(
                f"### windows-scope: `{m['decision']}` (would_defer: {m['would_defer']})\n\n"
                + "".join(f"- {r}\n" for r in m["reasons"])
                + "\n```json\n"
                + json.dumps(m, indent=2, sort_keys=True)
                + "\n```\n"
            )


def replay(path: str) -> int:
    try:
        with open(path, encoding="utf-8") as f:
            m = json.load(f)
        got = decide(m["record"])
    except Exception as e:  # noqa: BLE001
        print(f"replay: unreadable manifest: {e}", file=sys.stderr)
        return 2
    want = {k: m.get(k) for k in ("would_defer", "decision", "reasons")}
    if got != want:
        print(f"replay: MISMATCH recorded={want} recomputed={got}")
        return 1
    print(f"replay: OK decision={got['decision']} would_defer={got['would_defer']}")
    return 0


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--replay", metavar="MANIFEST", help="recompute a stored manifest's decision")
    ap.add_argument("--rules", default=DEFAULT_RULES)
    args = ap.parse_args(argv)
    if args.replay:
        return replay(args.replay)
    env = dict(os.environ)
    repo = env.get("GITHUB_REPOSITORY", "")
    api = Api(repo, env.get("GITHUB_TOKEN", ""), env.get("GITHUB_API_URL", "https://api.github.com"))
    try:
        record = gather(
            cwd=os.getcwd(),
            event=env.get("GITHUB_EVENT_NAME", ""),
            ref=env.get("GITHUB_REF", ""),
            repo=repo,
            mode=env.get("DEFERRAL_MODE", ""),
            api=api,
            rules_path=args.rules,
            script_path=os.path.abspath(__file__),
            now=_dt.datetime.now(_dt.timezone.utc).timestamp(),
        )
        d = decide(record)
    except Exception as e:  # noqa: BLE001 - never red the candidate
        record = {"schema": SCHEMA_VERSION, "gather_error": f"internal: {e!r}"}
        d = {"would_defer": False, "decision": "run", "reasons": [f"internal error: {e!r}"]}
    emit(manifest(record, d), env)
    return 0


if __name__ == "__main__":
    sys.exit(main())
