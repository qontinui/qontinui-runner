#!/usr/bin/env python3
"""Hermetic tests for scripts/ci/windows_scope.py.

Throwaway git repos and a stubbed GitHub API; no network. Run:
    python3 -I scripts/tests/test_windows_scope.py
"""

from __future__ import annotations

import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
SCRIPT = os.path.join(ROOT, "scripts", "ci", "windows_scope.py")
RULES = os.path.join(ROOT, "scripts", "ci", "windows-relevance.toml")


def load(name: str, path: str):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


ws = load("windows_scope", SCRIPT)

LEG = "test (windows-latest)"
REPO = "o/r"
NOW = 2_000_000_000.0
HOUR = 3600


class FakeApi:
    """Routes GET paths to canned answers; an Exception value is raised."""

    def __init__(self, routes: dict):
        self.routes = routes
        self.calls = 0

    def get(self, path, params=None):
        self.calls += 1
        if path not in self.routes:
            raise ws.GatherError(f"unrouted {path}")
        v = self.routes[path]
        if isinstance(v, Exception):
            raise v
        return v


class Repo:
    def __init__(self):
        self.dir = tempfile.mkdtemp(prefix="wscope-")
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.email", "t@example.invalid")
        self.git("config", "user.name", "t")
        self.git("config", "commit.gpgsign", "false")

    def git(self, *args, env=None):
        e = dict(os.environ)
        e.update(env or {})
        return subprocess.run(["git", *args], cwd=self.dir, check=True, capture_output=True,
                              text=True, env=e).stdout.strip()

    def write(self, rel, text):
        p = os.path.join(self.dir, *rel.split("/"))
        os.makedirs(os.path.dirname(p), exist_ok=True)
        with open(p, "w", encoding="utf-8", newline="\n") as f:
            f.write(text)

    def rm(self, rel):
        self.git("rm", "-q", rel)

    def commit(self, msg, at):
        self.git("add", "-A")
        d = f"@{int(at)} +0000"
        self.git("commit", "-q", "--allow-empty", "-m", msg,
                 env={"GIT_COMMITTER_DATE": d, "GIT_AUTHOR_DATE": d})
        return self.git("rev-parse", "HEAD")

    def close(self):
        shutil.rmtree(self.dir, ignore_errors=True)


def seed(repo: Repo) -> dict:
    """main: m0 -> m1 (tip). Returns shas."""
    repo.write("src-tauri/src/main.rs", "mod plain;\n#[cfg(windows)]\nmod winonly;\nfn main() {}\n")
    repo.write("src-tauri/src/plain.rs", "pub fn a() {}\n")
    repo.write("src-tauri/src/winonly.rs", "mod sub;\n")
    repo.write("src-tauri/src/winonly/sub.rs", "pub fn s() {}\n")
    repo.write("docs/readme.md", "hello\n")
    repo.write("src/app.tsx", "export const A = 1;\n")
    m0 = repo.commit("m0", NOW - 10 * HOUR)
    repo.write("docs/readme.md", "hello again\n")
    m1 = repo.commit("m1", NOW - 2 * HOUR)
    repo.git("update-ref", "refs/remotes/origin/main", m1)
    repo.git("checkout", "-q", "-b", "cand")
    return {"m0": m0, "m1": m1}


def routes(shas_verdicts: dict, head: str, open_pr=False, run_extra=None) -> dict:
    """shas_verdicts: main sha -> list of (status, conclusion) attempts for LEG, or None (no run)."""
    runs, r = [], {}
    rid = 100
    for sha, attempts in shas_verdicts.items():
        if attempts is None:
            continue
        rid += 1
        runs.append({"id": rid, "head_sha": sha})
        jobs = [{"name": LEG, "status": s, "conclusion": c} for s, c in attempts]
        jobs.append({"name": "test (ubuntu-22.04)", "status": "completed", "conclusion": "success"})
        r[f"/repos/{REPO}/actions/runs/{rid}/jobs"] = {"jobs": jobs}
    r[f"/repos/{REPO}/actions/workflows/ci.yml/runs"] = {"workflow_runs": runs}
    r[f"/repos/{REPO}/commits/{head}/pulls"] = (
        [{"state": "open", "head": {"sha": head}}] if open_pr else []
    )
    r.update(run_extra or {})
    return r


OK = [("completed", "success")]


class Base(unittest.TestCase):
    def setUp(self):
        self.repo = Repo()
        self.m = seed(self.repo)

    def tearDown(self):
        self.repo.close()

    def candidate(self, edits, rm=()):
        for rel, text in edits.items():
            self.repo.write(rel, text)
        for rel in rm:
            self.repo.rm(rel)
        return self.repo.commit("cand", NOW - HOUR)

    def run_gather(self, api, *, ref="refs/heads/merge-candidate/abc", event="push", mode="armed",
                   rules=RULES):
        rec = ws.gather(cwd=self.repo.dir, event=event, ref=ref, repo=REPO, mode=mode, api=api,
                        rules_path=rules, script_path=SCRIPT, now=NOW)
        return rec, ws.decide(rec)

    def healthy(self, head, **kw):
        return FakeApi(routes({self.m["m1"]: OK, self.m["m0"]: OK}, head, **kw))


class DecideArms(Base):
    def test_docs_only_candidate_defers_when_armed(self):
        h = self.candidate({"docs/readme.md": "changed\n"})
        rec, d = self.run_gather(self.healthy(h))
        self.assertEqual(d["decision"], "defer", d)
        self.assertTrue(d["would_defer"])
        self.assertEqual(rec["backstop"]["g"], self.m["m1"])

    def test_frontend_only_candidate_defers_when_armed(self):
        h = self.candidate({"src/app.tsx": "export const A = 2;\n"})
        _, d = self.run_gather(self.healthy(h))
        self.assertEqual(d["decision"], "defer", d)

    def test_shadow_never_defers_but_records_would_defer(self):
        h = self.candidate({"docs/readme.md": "changed\n"})
        for mode in ("", "shadow", "latched", "Armed", "armed "):
            _, d = self.run_gather(self.healthy(h), mode=mode)
            self.assertEqual(d["decision"], "run", mode)
            self.assertTrue(d["would_defer"], mode)

    def test_not_a_candidate_push_runs(self):
        h = self.candidate({"docs/readme.md": "changed\n"})
        for event, ref in (("pull_request", "refs/heads/merge-candidate/x"),
                           ("push", "refs/heads/main"),
                           ("workflow_dispatch", "refs/heads/merge-candidate/x"),
                           ("push", "refs/heads/feature/merge-candidate/x")):
            _, d = self.run_gather(self.healthy(h), event=event, ref=ref)
            self.assertEqual(d["decision"], "run")
            self.assertFalse(d["would_defer"])

    def test_every_candidate_prefix_is_accepted(self):
        h = self.candidate({"docs/readme.md": "changed\n"})
        for pfx in ("merge-candidate/", "merge-candidate-batch/", "merge-candidate-spec/"):
            _, d = self.run_gather(self.healthy(h), ref=f"refs/heads/{pfx}p1")
            self.assertEqual(d["decision"], "defer", pfx)

    def test_unreadable_rules_file_runs(self):
        h = self.candidate({"docs/readme.md": "changed\n"})
        bad = os.path.join(self.repo.dir, "bad.toml")
        with open(bad, "w") as f:
            f.write("this is = = not toml")
        _, d = self.run_gather(self.healthy(h), rules=bad)
        self.assertEqual(d["decision"], "run")
        self.assertIn("rules", d["reasons"][0])
        _, d = self.run_gather(self.healthy(h), rules=bad + ".missing")
        self.assertEqual(d["decision"], "run")

    def test_api_error_runs(self):
        h = self.candidate({"docs/readme.md": "changed\n"})
        r = routes({self.m["m1"]: OK}, h)
        r[f"/repos/{REPO}/commits/{h}/pulls"] = ws.GatherError("HTTP 403")
        _, d = self.run_gather(FakeApi(r))
        self.assertEqual(d["decision"], "run")
        r = routes({self.m["m1"]: OK}, h)
        r[f"/repos/{REPO}/actions/workflows/ci.yml/runs"] = ws.GatherError("HTTP 502")
        _, d = self.run_gather(FakeApi(r))
        self.assertEqual(d["decision"], "run")

    def test_no_merge_base_runs(self):
        h = self.candidate({"docs/readme.md": "changed\n"})
        self.repo.git("update-ref", "-d", "refs/remotes/origin/main")
        _, d = self.run_gather(self.healthy(h))
        self.assertEqual(d["decision"], "run")

    def test_pr_head_guard_runs(self):
        h = self.candidate({"docs/readme.md": "changed\n"})
        _, d = self.run_gather(self.healthy(h, open_pr=True))
        self.assertEqual(d["decision"], "run")
        self.assertIn("open pull request", d["reasons"][0])


class PureDecide(unittest.TestCase):
    """decide() alone: every unanswered field answers `run`."""

    def good(self):
        return {"event": "push", "ref": "refs/heads/merge-candidate/x", "mode": "armed",
                "base": "b", "windows_only_invariants": [], "pr_head_open": False,
                "health": {"g": "g"}, "backstop": {"g": "g"}, "max_files": 25,
                "diff": {"count": 1, "paths": [{"path": "docs/a.md", "rules": []}]}}

    def test_good_record_defers(self):
        self.assertEqual(ws.decide(self.good())["decision"], "defer")

    def test_each_missing_field_runs(self):
        for field in ("base", "windows_only_invariants", "pr_head_open", "health", "backstop",
                      "max_files", "diff"):
            with self.subTest(field=field):
                r = self.good()
                del r[field]
                d = ws.decide(r)
                self.assertEqual(d["decision"], "run", field)
                self.assertFalse(d["would_defer"], field)

    def test_unanswered_pr_guard_runs(self):
        r = self.good()
        r["pr_head_open"] = None
        self.assertEqual(ws.decide(r)["decision"], "run")


class Content(Base):
    def test_first_cfg_windows_in_head_runs(self):
        h = self.candidate({"src-tauri/src/plain.rs": "#[cfg(windows)]\npub fn a() {}\n"})
        rec, d = self.run_gather(self.healthy(h))
        self.assertEqual(d["decision"], "run")
        self.assertIn("R1", rec["diff"]["paths"][0]["rules"])

    def test_losing_last_cfg_windows_runs(self):
        self.repo.git("checkout", "-q", "main")
        self.repo.write("src-tauri/src/plain.rs", "#[cfg(target_os = \"windows\")]\npub fn a() {}\n")
        m2 = self.repo.commit("m2", NOW - 1.5 * HOUR)
        self.repo.git("update-ref", "refs/remotes/origin/main", m2)
        self.repo.git("checkout", "-q", "-B", "cand", m2)
        h = self.candidate({"src-tauri/src/plain.rs": "pub fn a() {}\n"})
        api = FakeApi(routes({m2: OK, self.m["m1"]: OK}, h))
        rec, d = self.run_gather(api)
        self.assertEqual(d["decision"], "run", d)
        self.assertIn("R1", rec["diff"]["paths"][0]["rules"])

    def test_plain_rust_file_defers(self):
        h = self.candidate({"src-tauri/src/plain.rs": "pub fn a() { let _ = 1; }\n"})
        _, d = self.run_gather(self.healthy(h))
        self.assertEqual(d["decision"], "defer", d)

    def test_path_inside_gated_module_runs(self):
        h = self.candidate({"src-tauri/src/winonly/sub.rs": "pub fn s() { let _ = 2; }\n"})
        rec, d = self.run_gather(self.healthy(h))
        self.assertEqual(d["decision"], "run", d)
        self.assertIn("R2", rec["diff"]["paths"][0]["rules"])

    def test_undeclared_module_counts_as_gated(self):
        h = self.candidate({"src-tauri/src/orphan.rs": "pub fn o() {}\n"})
        rec, d = self.run_gather(self.healthy(h))
        self.assertEqual(d["decision"], "run")
        self.assertIn("R2", rec["diff"]["paths"][0]["rules"])

    def test_platform_scope_glob_runs(self):
        for path in ("src-tauri/Cargo.toml", "scripts/lib/x.ps1", "crates/pty-holder/src/a.rs",
                     "src-tauri/tauri.conf.json"):
            with self.subTest(path=path):
                self.repo.git("checkout", "-q", "-B", "cand", self.m["m1"])
                h = self.candidate({path: "x\n"})
                rec, d = self.run_gather(self.healthy(h))
                self.assertEqual(d["decision"], "run", path)
                self.assertTrue(any(r.startswith("R3") for r in rec["diff"]["paths"][0]["rules"]))

    def test_policy_scope_runs(self):
        for path in (".github/workflows/release.yml", "src/lib/authService.ts",
                     "src-tauri/migrations/0001.sql", "scripts/ci/windows-relevance.toml",
                     "deploy/x.yaml", "clippy.toml"):
            with self.subTest(path=path):
                self.repo.git("checkout", "-q", "-B", "cand", self.m["m1"])
                h = self.candidate({path: "x\n"})
                rec, d = self.run_gather(self.healthy(h))
                self.assertEqual(d["decision"], "run", path)
                self.assertTrue(any(r.startswith("R4") for r in rec["diff"]["paths"][0]["rules"]))

    def test_more_than_max_files_runs(self):
        h = self.candidate({f"docs/n{i}.md": "x\n" for i in range(26)})
        rec, d = self.run_gather(self.healthy(h))
        self.assertEqual(d["decision"], "run")
        self.assertIn("R5", d["reasons"][0])
        self.assertEqual(len(rec["diff"]["listed"]), 25)

    def test_exactly_max_files_can_defer(self):
        h = self.candidate({f"docs/n{i}.md": "x\n" for i in range(25)})
        _, d = self.run_gather(self.healthy(h))
        self.assertEqual(d["decision"], "defer")

    def test_windows_only_invariant_keeps_the_leg(self):
        h = self.candidate({"docs/readme.md": "changed\n"})
        rules = os.path.join(self.repo.dir, "rules.toml")
        with open(RULES, encoding="utf-8") as f:
            text = f.read().replace("windows_only_invariant_tests = []",
                                    'windows_only_invariant_tests = ["inv::t"]')
        with open(rules, "w", encoding="utf-8") as f:
            f.write(text)
        _, d = self.run_gather(self.healthy(h), rules=rules)
        self.assertEqual(d["decision"], "run")
        self.assertIn("invariant", d["reasons"][0])


class Backstop(Base):
    def test_red_latest_main_push_suspends(self):
        h = self.candidate({"docs/readme.md": "changed\n"})
        for concl in ("failure", "timed_out", "cancelled", "skipped"):
            api = FakeApi(routes({self.m["m1"]: [("completed", concl)], self.m["m0"]: OK}, h))
            _, d = self.run_gather(api)
            self.assertEqual(d["decision"], "run", concl)
            self.assertIn("backstop suspended", d["reasons"][0])

    def test_rerun_success_does_not_lift_suspension(self):
        h = self.candidate({"docs/readme.md": "changed\n"})
        api = FakeApi(routes({self.m["m1"]: [("completed", "failure"), ("completed", "success")],
                              self.m["m0"]: OK}, h))
        _, d = self.run_gather(api)
        self.assertEqual(d["decision"], "run")

    def test_later_green_push_lifts_suspension(self):
        h = self.candidate({"docs/readme.md": "changed\n"})
        api = FakeApi(routes({self.m["m1"]: OK, self.m["m0"]: [("completed", "failure")]}, h))
        _, d = self.run_gather(api)
        self.assertEqual(d["decision"], "defer")

    def test_in_flight_young_sha_walks_to_parent(self):
        h = self.candidate({"docs/readme.md": "changed\n"})
        api = FakeApi(routes({self.m["m1"]: [("in_progress", None)], self.m["m0"]: OK}, h))
        rec, d = self.run_gather(api)
        self.assertEqual(d["decision"], "defer", d)
        self.assertEqual(rec["backstop"]["g"], self.m["m0"])

    def test_no_verdict_past_t_max_suspends(self):
        self.repo.git("checkout", "-q", "main")
        self.repo.write("docs/readme.md", "old\n")
        old = self.repo.commit("old", NOW - 30 * HOUR)
        self.repo.git("update-ref", "refs/remotes/origin/main", old)
        self.repo.git("checkout", "-q", "-B", "cand", old)
        h = self.candidate({"src/app.tsx": "x\n"})
        api = FakeApi(routes({self.m["m1"]: OK}, h))
        _, d = self.run_gather(api)
        self.assertEqual(d["decision"], "run")
        self.assertIn("T_max", d["reasons"][0])

    def test_red_push_newer_than_base_suspends(self):
        h = self.candidate({"docs/readme.md": "changed\n"})
        self.repo.git("checkout", "-q", "main")
        self.repo.write("src/app.tsx", "main moved\n")
        m2 = self.repo.commit("m2", NOW - 0.5 * HOUR)
        self.repo.git("update-ref", "refs/remotes/origin/main", m2)
        self.repo.git("checkout", "-q", "cand")
        api = FakeApi(routes({m2: [("completed", "failure")], self.m["m1"]: OK}, h))
        _, d = self.run_gather(api)
        self.assertEqual(d["decision"], "run")
        self.assertIn(m2, d["reasons"][0])

    def test_difference_set_spans_lands_since_g(self):
        # m1's leg is unverified (in flight) so G = m0, and m1's change is in D.
        self.repo.git("checkout", "-q", "main")
        self.repo.write("src-tauri/src/plain.rs", "#[cfg(unix)]\npub fn a() {}\n")
        m2 = self.repo.commit("m2", NOW - 1.5 * HOUR)
        self.repo.git("update-ref", "refs/remotes/origin/main", m2)
        self.repo.git("checkout", "-q", "-B", "cand", m2)
        h = self.candidate({"docs/readme.md": "changed\n"})
        api = FakeApi(routes({m2: [("in_progress", None)], self.m["m1"]: OK}, h))
        rec, d = self.run_gather(api)
        self.assertEqual(rec["backstop"]["g"], self.m["m1"])
        self.assertEqual(d["decision"], "run")
        self.assertTrue(any(p["path"] == "src-tauri/src/plain.rs" for p in rec["diff"]["paths"]))


class Replay(Base):
    def test_round_trip_and_tamper(self):
        h = self.candidate({"docs/readme.md": "changed\n"})
        rec, d = self.run_gather(self.healthy(h))
        m = ws.manifest(rec, d)
        p = os.path.join(self.repo.dir, "m.json")
        with open(p, "w", encoding="utf-8") as f:
            json.dump(m, f)
        self.assertEqual(ws.replay(p), 0)
        m["record"]["diff"]["paths"][0]["rules"] = ["R1"]
        with open(p, "w", encoding="utf-8") as f:
            json.dump(m, f)
        self.assertEqual(ws.replay(p), 1)
        with open(p, "w", encoding="utf-8") as f:
            f.write("{not json")
        self.assertEqual(ws.replay(p), 2)

    def test_emit_writes_one_manifest_notice_and_outputs(self):
        h = self.candidate({"docs/readme.md": "50% changed\n"})
        rec, d = self.run_gather(self.healthy(h))
        out = os.path.join(self.repo.dir, "out")
        summ = os.path.join(self.repo.dir, "summary")
        import contextlib
        import io
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            ws.emit(ws.manifest(rec, d), {"GITHUB_OUTPUT": out, "GITHUB_STEP_SUMMARY": summ})
        lines = [l for l in buf.getvalue().splitlines() if l.startswith("::notice title=windows-deferral-manifest::")]
        self.assertEqual(len(lines), 1)
        with open(out, encoding="utf-8") as f:
            self.assertIn("decision=defer", f.read())

    def test_rules_version_covers_script_and_rules(self):
        a = ws.rules_version(SCRIPT, RULES)
        self.assertRegex(a, r"^[0-9a-f]{64}$")
        other = os.path.join(self.repo.dir, "r.toml")
        with open(RULES, "rb") as f, open(other, "wb") as g:
            g.write(f.read() + b"\n# changed\n")
        self.assertNotEqual(a, ws.rules_version(SCRIPT, other))


class ReviewRegressions(Base):
    """Cases from the pre-PR review of R19 (each was a wrong `defer`)."""

    def test_rustfmt_wrapped_cfg_is_r1(self):
        h = self.candidate({"src-tauri/src/plain.rs":
                            "#[cfg(any(\n    target_os = \"macos\",\n    target_os = \"windows\"\n))]\npub fn a() {}\n"})
        rec, d = self.run_gather(self.healthy(h))
        self.assertEqual(d["decision"], "run")
        self.assertIn("R1", rec["diff"]["paths"][0]["rules"])

    def test_windows_crate_path_is_r1(self):
        h = self.candidate({"src-tauri/src/plain.rs": "use windows::Win32::Foundation::HWND;\n"})
        rec, d = self.run_gather(self.healthy(h))
        self.assertEqual(d["decision"], "run")
        self.assertIn("R1", rec["diff"]["paths"][0]["rules"])

    def test_nested_cargo_config_is_r3(self):
        h = self.candidate({"src-tauri/.cargo/config.toml": "[build]\n"})
        rec, d = self.run_gather(self.healthy(h))
        self.assertEqual(d["decision"], "run")
        self.assertTrue(any(r.startswith("R3") for r in rec["diff"]["paths"][0]["rules"]))

    def test_file_inside_an_auth_directory_is_r4(self):
        h = self.candidate({"src/auth/session.ts": "export {};\n"})
        rec, d = self.run_gather(self.healthy(h))
        self.assertEqual(d["decision"], "run")
        self.assertTrue(any(r.startswith("R4") for r in rec["diff"]["paths"][0]["rules"]))

    def test_an_earlier_red_run_of_a_repushed_sha_suspends(self):
        h = self.candidate({"docs/readme.md": "changed\n"})
        r = routes({self.m["m1"]: OK, self.m["m0"]: OK}, h)
        runs = r[f"/repos/{REPO}/actions/workflows/ci.yml/runs"]["workflow_runs"]
        runs.append({"id": 999, "head_sha": self.m["m1"]})  # older run, same sha
        r[f"/repos/{REPO}/actions/runs/999/jobs"] = {
            "jobs": [{"name": LEG, "status": "completed", "conclusion": "failure"}]}
        _, d = self.run_gather(FakeApi(r))
        self.assertEqual(d["decision"], "run")
        self.assertIn("backstop suspended", d["reasons"][0])

    def test_truncated_job_list_runs(self):
        h = self.candidate({"docs/readme.md": "changed\n"})
        r = routes({self.m["m1"]: OK, self.m["m0"]: OK}, h)
        for k, v in r.items():
            if k.endswith("/jobs"):
                v["total_count"] = 1000
        _, d = self.run_gather(FakeApi(r))
        self.assertEqual(d["decision"], "run")
        self.assertIn("truncated", d["reasons"][0])

    def test_manifest_notice_escaping_round_trips(self):
        h = self.candidate({"docs/readme.md": "changed\n"})
        rec, d = self.run_gather(self.healthy(h))
        rec["note"] = "50% done\r\n::error::injected"
        import contextlib
        import io
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            ws.emit(ws.manifest(rec, d), {})
        out = buf.getvalue().splitlines()
        self.assertEqual(len(out), 1, out)
        body = out[0].split("::", 2)[2]
        decoded = body.replace("%0A", "\n").replace("%0D", "\r").replace("%25", "%")
        self.assertEqual(json.loads(decoded)["record"]["note"], rec["note"])


class ModuleGate(unittest.TestCase):
    def test_wrapped_attribute_gates(self):
        text = ("#[cfg(all(\n    target_os = \"windows\",\n    not(feature = \"x\")\n))]\nmod imp;\n")
        self.assertTrue(ws._module_decl_gated(text, "imp"))

    def test_wrapped_attribute_last_item_without_comma_gates(self):
        text = ("use a::b;\n#[cfg(any(\n    target_os = \"macos\",\n    target_os = \"windows\"\n))]\n"
                "/// docs\npub mod imp;\n")
        self.assertTrue(ws._module_decl_gated(text, "imp"))

    def test_cfg_if_block_gates(self):
        text = "cfg_if::cfg_if! {\n    if #[cfg(windows)] {\n        mod imp;\n    }\n}\n"
        self.assertTrue(ws._module_decl_gated(text, "imp"))

    def test_plain_module_after_gated_item_is_ungated(self):
        text = "#[cfg(windows)]\nmod w;\n#[derive(Debug)]\npub mod plain;\n"
        self.assertFalse(ws._module_decl_gated(text, "plain"))
        self.assertTrue(ws._module_decl_gated(text, "w"))

    def test_module_after_closed_cfg_if_is_ungated(self):
        text = "cfg_if::cfg_if! {\n    if #[cfg(windows)] {\n        mod imp;\n    }\n}\nmod plain;\n"
        self.assertFalse(ws._module_decl_gated(text, "plain"))

    def test_attribute_with_a_trailing_comment_gates(self):
        self.assertTrue(ws._module_decl_gated("#[cfg(windows)] // see note;\nmod imp;\n", "imp"))

    def test_a_platform_word_after_a_cfg_is_not_r1(self):
        self.assertFalse(ws.platform_cfg("#[cfg(test)]\nmod t {} // close all windows\n"))
        self.assertTrue(ws.platform_cfg("#[cfg(any(\n  test,\n  target_os = \"windows\"\n))]\n"))
        self.assertTrue(ws.platform_cfg("if cfg!(windows) { }"))

    def test_undeclared_module_is_none(self):
        self.assertIsNone(ws._module_decl_gated("mod other;\n", "imp"))


class Globs(unittest.TestCase):
    def test_glob_semantics(self):
        rx = ws.glob_rx
        self.assertTrue(rx("Cargo.toml").match("src-tauri/Cargo.toml"))
        self.assertTrue(rx("*.ps1").match("a/b/c.ps1"))
        self.assertFalse(rx("scripts/lib/**").match("scripts/library.sh"))
        self.assertTrue(rx("scripts/lib/**").match("scripts/lib/a/b.ps1"))
        self.assertTrue(rx("**/auth*").match("authz.rs"))
        self.assertTrue(rx("**/auth*").match("a/b/auth.rs"))
        self.assertFalse(rx(".github/workflows/ci.yml").match("x/.github/workflows/ci.yml"))


if __name__ == "__main__":
    unittest.main(verbosity=1)
