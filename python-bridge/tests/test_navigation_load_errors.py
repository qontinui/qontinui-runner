"""A refused navigation load must be reported at error level, in full.

The library raises ``NavigationConfigurationError`` (carrying ``.errors``) when
states/transitions cannot be honoured. A stand-in class is used here so the test
also runs against a library that predates the exception, or with none installed.
"""

import json
from types import SimpleNamespace

import executor_core


class _FakeNavigationConfigurationError(Exception):
    def __init__(self, errors: list[str]) -> None:
        super().__init__("navigation configuration refused")
        self.errors = errors


def _core(monkeypatch, failure: Exception):
    def load_configuration(_config):
        raise failure

    monkeypatch.setattr(
        executor_core,
        "navigation_api",
        SimpleNamespace(load_configuration=load_configuration),
        raising=False,
    )
    logs: list[tuple[str, str]] = []
    core = executor_core.ExecutorCore(
        lambda level, message: logs.append((level, message)),
        lambda *_args: None,
    )
    core.config = {}
    return core, logs


def _errors(logs):
    return [message for level, message in logs if level == "error"]


def test_refusal_is_an_error_listing_every_problem(monkeypatch):
    problems = ["transition t1: unknown state 'a'", "state s2: no images"]
    core, logs = _core(monkeypatch, _FakeNavigationConfigurationError(problems))

    core._initialize_navigation()

    [message] = _errors(logs)
    assert "navigation is unavailable" in message
    for problem in problems:
        assert problem in message


def test_failure_without_error_list_is_still_an_error(monkeypatch):
    core, logs = _core(monkeypatch, RuntimeError("boom"))

    core._initialize_navigation()

    [message] = _errors(logs)
    assert "boom" in message


def test_load_still_succeeds_when_navigation_is_refused(monkeypatch, tmp_path):
    core, logs = _core(monkeypatch, _FakeNavigationConfigurationError(["bad"]))
    monkeypatch.setattr(executor_core, "QONTINUI_AVAILABLE", True)
    # Only navigation is under test; the other load stages need the library.
    for stage in (
        "_process_images",
        "_process_state_images",
        "_process_state_regions_and_locations",
        "_configure_execution_mode",
        "_process_workflows",
        "_initialize_executors",
    ):
        monkeypatch.setattr(core, stage, lambda: None)
    monkeypatch.setattr(executor_core.tempfile, "mkdtemp", lambda **_: str(tmp_path))
    config_path = tmp_path / "config.json"
    config_path.write_text(json.dumps({}))

    assert core.load_configuration(str(config_path)) is True
    assert any("bad" in message for message in _errors(logs))
