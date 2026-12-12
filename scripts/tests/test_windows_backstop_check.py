#!/usr/bin/env python3
"""Hermetic tests for scripts/ci/windows_backstop_check.py.

Throwaway git repo and a stubbed GitHub API; no network. Run:
    python3 -I scripts/tests/test_windows_backstop_check.py
"""

from __future__ import annotations

import importlib.util
import json
import os
import sys
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


t = load("test_windows_scope", os.path.join(HERE, "test_windows_scope.py"))
bc = load("windows_backstop_check", os.path.join(ROOT, "scripts", "ci", "windows_backstop_check.py"))
ws = bc.ws
REPO, RULES, NOW, HOUR, OK = t.REPO, t.RULES, t.NOW, t.HOUR, t.OK


def manifest_routes(sha, decision, cr_id):
    m = {"decision": decision, "would_defer": decision == "defer"}
    return {
        f"/repos/{REPO}/commits/{sha}/check-runs": {
            "check_runs": [{"id": cr_id, "status": "completed", "conclusion": "success"}]
        },
        f"/repos/{REPO}/check-runs/{cr_id}/annotations": [
            {"title": ws.MANIFEST_TITLE, "message": json.dumps(m)}
        ],
    }


def no_manifest(sha):
    return {f"/repos/{REPO}/commits/{sha}/check-runs": {"check_runs": []}}


class BackstopCheck(unittest.TestCase):
    def setUp(self):
        self.repo = t.Repo()
        self.m = t.seed(self.repo)  # m0 -> m1 on main
        self.repo.git("checkout", "-q", "main")
        self.repo.write("docs/a.md", "a\n")
        self.l1 = self.repo.commit("l1", NOW - HOUR)  # a candidate tip
        self.repo.write("docs/b.md", "b\n")
        self.l2 = self.repo.commit("l2", NOW - 0.5 * HOUR)  # HEAD of this main push

    def tearDown(self):
        self.repo.close()

    def check(self, routes, leg="failure", counterpart="success"):
        return bc.check(api=t.FakeApi(routes), repo=REPO, cwd=self.repo.dir, head=self.l2,
                        leg_result=leg, counterpart_result=counterpart, rules_path=RULES)

    def base_routes(self):
        # G = m1 (its leg passed); l1 has no main verdict yet.
        return t.routes({self.m["m1"]: OK, self.m["m0"]: OK}, self.l2)

    def test_all_green_passes(self):
        code, level, _ = self.check({}, leg="success")
        self.assertEqual((code, level), (0, "notice"))

    def test_both_platforms_red_is_not_platform_only(self):
        code, level, msg = self.check({}, leg="failure", counterpart="failure")
        self.assertEqual(code, 0)
        self.assertIn("not a platform-only red", msg)

    def test_windows_only_red_with_a_deferred_land_fails(self):
        r = self.base_routes()
        r.update(manifest_routes(self.l1, "defer", 1))
        r.update(no_manifest(self.l2))
        code, level, msg = self.check(r)
        self.assertEqual((code, level), (1, "error"))
        self.assertIn("escape candidate", msg)
        self.assertIn(self.l1, msg)
        self.assertIn("scripts/ci/windows-candidate-deferral.md", msg)

    def test_windows_only_red_without_a_deferred_land_is_ordinary(self):
        r = self.base_routes()
        r.update(manifest_routes(self.l1, "run", 1))
        r.update(no_manifest(self.l2))
        code, level, msg = self.check(r)
        self.assertEqual((code, level), (0, "notice"))
        self.assertIn("ordinary red main", msg)

    def test_unreadable_window_fails_toward_off(self):
        r = self.base_routes()
        r[f"/repos/{REPO}/commits/{self.l1}/check-runs"] = ws.GatherError("HTTP 502")
        r.update(no_manifest(self.l2))
        code, level, msg = self.check(r)
        self.assertEqual((code, level), (1, "error"))
        self.assertIn("escape UNKNOWN", msg)

    def test_scope_ran_with_no_manifest_is_unknown(self):
        r = self.base_routes()
        r[f"/repos/{REPO}/commits/{self.l1}/check-runs"] = {
            "check_runs": [{"id": 7, "status": "completed", "conclusion": "success"}]}
        r[f"/repos/{REPO}/check-runs/7/annotations"] = []
        r.update(no_manifest(self.l2))
        code, _, msg = self.check(r)
        self.assertEqual(code, 1)
        self.assertIn("escape UNKNOWN", msg)

    def test_no_verified_sha_is_unknown(self):
        r = t.routes({self.m["m1"]: [("completed", "failure")]}, self.l2)
        code, _, msg = self.check(r)
        self.assertEqual(code, 1)
        self.assertIn("escape UNKNOWN", msg)

    def test_window_excludes_g_and_includes_head(self):
        r = self.base_routes()
        w = bc.window(t.FakeApi(r), REPO, self.repo.dir, self.l2, ws.load_rules(RULES))
        self.assertEqual(w["g"], self.m["m1"])
        self.assertEqual(w["lands"], [self.l2, self.l1])

    def test_consecutive_windows_only_reds_without_deferral_are_ordinary(self):
        # l1's own main push was already a Windows-only red; G is m1 behind it.
        r = t.routes({self.l1: [("completed", "failure")], self.m["m1"]: OK, self.m["m0"]: OK},
                     self.l2)
        r.update(manifest_routes(self.l1, "run", 1))
        r.update(no_manifest(self.l2))
        code, level, msg = self.check(r)
        self.assertEqual((code, level), (0, "notice"), msg)
        self.assertIn("ordinary red main", msg)


if __name__ == "__main__":
    unittest.main(verbosity=1)
