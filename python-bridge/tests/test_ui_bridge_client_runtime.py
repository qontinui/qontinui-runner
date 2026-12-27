"""The bridge's UI Bridge client runs under the pinned qontinui's UIBridgeRuntime.

These tests load and run machines through the real client, with only the HTTP
session replaced.
"""

from types import SimpleNamespace

import pytest

from executor_commands.state_machine import StateMachineCommands, build_sm_runtime
from qontinui_executor import QontinuiExecutor
from ui_bridge_http_client import ResolvingUIBridgeClient, UIBridgeHTTPClient

BASE = "http://127.0.0.1:9999"


class FakeResponse:
    def __init__(self, body):
        self._body = body

    def raise_for_status(self):
        pass

    def json(self):
        return self._body


class FakeSession:
    """Records every POST; answers each with ``answer``."""

    def __init__(self):
        self.posts = []
        self.answer = {"success": True, "data": {"success": True}}

    def get(self, url, timeout):
        return FakeResponse({"success": True, "data": {"elements": [{"id": "old-a"}]}})

    def post(self, url, json, timeout):
        self.posts.append((url.removeprefix(BASE), json))
        return FakeResponse(self.answer)


class FakeResolver:
    remap = {"old-a": "new-a", "old-b": "new-b"}

    def build_remap(self, elements):
        return self.remap

    def get_reverse_remap(self):
        return {}

    def resolve_id(self, element_id):
        return self.remap.get(element_id, element_id)


@pytest.fixture
def session():
    return FakeSession()


@pytest.fixture
def client(session):
    inner = UIBridgeHTTPClient(BASE)
    inner._session = session
    return ResolvingUIBridgeClient(inner, FakeResolver())


def stored_machine(*actions):
    """A state machine in the API's list format."""
    return {
        "states": [
            {"state_id": "s1", "name": "One", "element_ids": ["old-a"]},
            {"state_id": "s2", "name": "Two", "element_ids": ["old-b"]},
        ],
        "transitions": [
            {
                "transition_id": "t",
                "name": "T",
                "from_states": ["s1"],
                "activate_states": ["s2"],
                "exit_states": ["s1"],
                "actions": list(actions),
            }
        ],
    }


def load(client, *actions):
    return build_sm_runtime(stored_machine(*actions), client)


ACTION = "/ui-bridge/control/element/new-a/action"
WAITS = {"visible": True, "enabled": True}


@pytest.mark.parametrize(
    ("action", "path", "body"),
    [
        (
            {"type": "click", "target": "old-a"},
            ACTION,
            {"action": "click", "waitOptions": WAITS},
        ),
        (
            {"type": "type", "target": "old-a", "text": "hi"},
            ACTION,
            {"action": "type", "params": {"text": "hi"}, "waitOptions": WAITS},
        ),
        (
            {"type": "hover", "target": "old-a"},
            ACTION,
            {"action": "hover"},
        ),
        (
            {"type": "drag", "target": "old-a", "drag_target": "old-b"},
            ACTION,
            {"action": "drag", "params": {"target": {"elementId": "new-b"}}},
        ),
        (
            {"type": "navigate", "url": "/settings"},
            "/ui-bridge/control/page/navigate",
            {"url": "/settings"},
        ),
    ],
)
def test_a_transition_loads_and_sends_its_action(client, session, action, path, body):
    result = load(client, action).execute_transition("t")

    assert result.success, result.error
    assert session.posts == [(path, body)]


def test_a_refused_action_fails_the_transition(client, session):
    session.answer = {"success": False, "error": "element is not visible"}

    result = load(client, {"type": "click", "target": "old-a"}).execute_transition("t")

    assert not result.success
    assert "element is not visible" in result.error


# What src/lib/compile-state-machine.ts writes for a spec's click.
COMPILED = {
    "target": {"role": "button", "text": "New"},
    "action": "click",
    "waitAfter": {"type": "idle", "timeout": 1000},
}


@pytest.mark.parametrize(
    "action",
    [
        COMPILED,
        # Steps the transition editor saves unfinished.
        {"type": "click"},
        {"type": "type", "target": "old-a"},
        {"type": "select", "target": "old-a"},
        {"type": "navigate", "url": ""},
    ],
)
def test_an_action_that_cannot_run_fails_only_its_own_run(client, session, action):
    runtime = load(client, action)

    assert [t.id for t in runtime.get_available_transitions()] == ["t"]

    result = runtime.execute_transition("t")
    assert not result.success
    assert "action 1 of 1 failed" in result.error
    assert session.posts == []


@pytest.mark.parametrize(
    ("action", "seconds"),
    [({"type": "wait"}, 1.0), ({"type": "wait", "delay_ms": 20}, 0.02)],
)
def test_a_wait_without_a_delay_waits_the_displayed_second(client, monkeypatch, action, seconds):
    slept = []
    monkeypatch.setattr("qontinui.state_machine.ui_bridge_runtime.time.sleep", slept.append)

    result = load(client, action).execute_transition("t")

    assert result.success, result.error
    assert slept[0] == seconds


def test_a_transition_saved_with_null_actions_does_not_refuse_the_machine(client):
    machine = stored_machine()
    machine["transitions"][0]["actions"] = None

    runtime = build_sm_runtime(machine, client)

    assert [t.id for t in runtime.get_available_transitions()] == ["t"]


def test_a_transition_with_an_unknown_field_is_named_in_the_error(client):
    # The export's format, whose transitions reach the runtime as they are stored.
    machine = StateMachineCommands._normalize_sm_config(stored_machine())
    machine["transitions"]["t"]["zz"] = 1

    with pytest.raises(ValueError, match="'t'.*zz"):
        build_sm_runtime(machine, client)


@pytest.mark.parametrize("action", [{"type": "click", "target": "old-a"}, COMPILED])
def test_a_machine_saved_in_the_list_format_is_reloaded(action):
    logs = []
    host = SimpleNamespace(
        _get_sm_persistence=lambda: SimpleNamespace(
            has_data=lambda: True,
            load_config=lambda: stored_machine(action),
        ),
        _get_runner_api_base=lambda: BASE,
        event_manager=SimpleNamespace(emit_log=lambda *entry: logs.append(entry)),
    )

    QontinuiExecutor._try_reload_state_machine(host)

    assert host._ui_bridge_runtime.get_statistics()["transitions"]["registered"] == 1
    assert logs == [("info", "Auto-reloaded persisted state machine")]
