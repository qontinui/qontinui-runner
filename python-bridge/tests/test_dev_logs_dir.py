"""The bridge's captures go to the dev-logs dir the runner names.

The bridge used to derive ``.dev-logs`` from its own file path. For a runner built in a
worktree allocation that is a directory beside the checkout, which nothing removes.
"""

import ast
from pathlib import Path

from executor_commands._shared import dev_logs_dir

BRIDGE = Path(__file__).resolve().parent.parent

# The files that may spell the workspace's ``.dev-logs``.
ALLOWED = {
    "executor_commands/_shared.py",  # the fallback for a bridge started by hand
    "automation_results.py",  # reads the dev services' logs, never creates the dir
}


def test_the_runners_directory_wins(monkeypatch, tmp_path):
    monkeypatch.setenv("QONTINUI_DEV_LOGS_DIR", str(tmp_path))
    assert dev_logs_dir() == tmp_path


def test_without_a_runner_it_is_beside_the_checkout(monkeypatch):
    monkeypatch.delenv("QONTINUI_DEV_LOGS_DIR", raising=False)
    assert dev_logs_dir() == BRIDGE.parent.parent / ".dev-logs"


def test_no_other_module_builds_the_path():
    found = set()
    for path in BRIDGE.rglob("*.py"):
        rel = path.relative_to(BRIDGE)
        if rel.parts[0] == "tests" or any(p.startswith(".") for p in rel.parts):
            continue
        for node in ast.walk(ast.parse(path.read_text(encoding="utf-8"))):
            if (
                isinstance(node, ast.BinOp)
                and isinstance(node.op, ast.Div)
                and isinstance(node.right, ast.Constant)
                and node.right.value == ".dev-logs"
            ):
                found.add(rel.as_posix())
    assert found == ALLOWED
