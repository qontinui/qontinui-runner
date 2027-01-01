"""A ``RUN_WORKFLOW`` runs the workflow it calls as often as its ``repetition`` says, and
workflows that call each other without an end stop.

The library's actions are replaced. Calls inside a LOOP or an IF are made by the library
and are not covered here."""

import asyncio
from types import SimpleNamespace
from typing import Any

import pytest

import gui_automation
from execution_tree import ExecutionTree
from gui_automation import MAX_NESTED_WORKFLOWS, GUIAutomation
from qontinui_executor import EventType, QontinuiExecutor


class Host:
    """The automation module with workflows, and a library whose actions end as told."""

    def __init__(self, workflows: dict[str, list[dict[str, Any]]], ends: list[bool]) -> None:
        self.ends = iter(ends)
        self.ran: list[str] = []
        self.events: list[tuple[str, Any]] = []
        self.errors: list[str] = []
        self.slept: list[float] = []
        self.now = 0.0
        self.gui = GUIAutomation(
            emit_log_fn=lambda level, text: self.errors.append(text) if level == "error" else None,
            emit_tree_event_fn=lambda event, node, _extra: self.events.append((event, node)),
            execution_tree=ExecutionTree(),
            unified_data_collector=None,
            action_executor=SimpleNamespace(execute_action=self.execute_action),
            state_executor=None,
            workflows={k: {"name": k, "actions": v} for k, v in workflows.items()},
            images={},
            get_image_name_fn=lambda _id: None,
            get_action_definition_fn=lambda _type: SimpleNamespace(
                is_expandable=True, to_dict=dict
            ),
        )
        self.gui.set_running(True)

    async def execute_action(self, action: Any) -> bool:
        self.ran.append(action.id)
        return next(self.ends, True)

    def sleep(self, seconds: float) -> None:
        self.slept.append(seconds)
        self.now += seconds

    def run(self, workflow_id: str) -> bool:
        return asyncio.run(self.gui.execute_workflow(workflow_id))

    def started(self) -> list[str]:
        return [node.id for event, node in self.events if event == "workflow_started"]


def call(workflow_id: str, action_id: str = "call", **config: Any) -> dict[str, Any]:
    config["workflowId"] = workflow_id
    return {"id": action_id, "type": "RUN_WORKFLOW", "config": config}


@pytest.fixture
def host(monkeypatch: pytest.MonkeyPatch):
    def make(workflows: dict[str, list[dict[str, Any]]], ends: tuple[bool, ...] = ()) -> Host:
        host = Host(
            {"save": [{"id": "press", "type": "KEY_PRESS", "config": {}}], **workflows}, list(ends)
        )
        monkeypatch.setattr(gui_automation, "QONTINUI_AVAILABLE", True)
        monkeypatch.setattr(
            gui_automation, "Action", lambda **fields: SimpleNamespace(**fields), raising=False
        )
        monkeypatch.setattr(
            gui_automation,
            "registry",
            SimpleNamespace(get_workflow=lambda _id: None),
            raising=False,
        )
        monkeypatch.setattr(
            gui_automation,
            "time",
            SimpleNamespace(time=lambda: host.now, monotonic=lambda: host.now, sleep=host.sleep),
        )
        return host

    return make


@pytest.mark.parametrize("name", ["repetition", "workflowRepetition"])
@pytest.mark.parametrize(("enabled", "runs"), [(True, 4), (False, 1)])
def test_a_called_workflow_repeats_as_its_repetition_says(host, name, enabled, runs):
    h = host({"main": [call("save", **{name: {"enabled": enabled, "maxRepeats": 3}})]})
    assert h.run("main") is True
    # The first run, and three repeats.
    assert h.ran == ["press"] * runs


@pytest.mark.parametrize("config", [{}, {"repetition": None}, {"repetition": {"enabled": False}}])
def test_a_call_without_a_repeat_runs_once(host, config):
    h = host({"main": [call("save", **config)]})
    assert h.run("main") is True
    assert h.ran == ["press"]


def test_the_name_of_the_format_comes_first(host):
    h = host(
        {
            "main": [
                call(
                    "save",
                    repetition={"enabled": True, "maxRepeats": 1},
                    workflowRepetition={"enabled": True, "maxRepeats": 5},
                )
            ]
        }
    )
    assert h.run("main") is True
    assert h.ran == ["press"] * 2


@pytest.mark.parametrize(
    ("until_success", "ends", "success"),
    [
        (True, (False, True), True),
        (True, (False, False, False), False),
        (False, (True, True, True), True),
        # A failed run does not end it, as a failed action does not end a workflow.
        (False, (False, True, True), False),
        (False, (True, True, False), False),
    ],
)
def test_a_repeat_after_a_failed_run(host, until_success, ends, success):
    repetition = {"enabled": True, "maxRepeats": 2, "untilSuccess": until_success}
    h = host({"main": [call("save", repetition=repetition)]}, ends)
    assert h.run("main") is success
    assert len(h.ran) == len(ends)
    # A failed try before the success is neither the call's own failure nor its caller's.
    last = {node.id: node.status for _event, node in h.events}
    assert (last["call"], last["main"]) == (("success",) * 2 if success else ("failed",) * 2)


def test_the_delay_is_waited_between_runs_only(host):
    repetition = {"enabled": True, "maxRepeats": 2, "delay": 1500}
    h = host({"main": [call("save", repetition=repetition)]})
    assert h.run("main") is True
    # Every action is followed by a pause of 0.5 s: three in "save" and the call itself.
    assert sum(h.slept) == pytest.approx(2 * 1.5 + 4 * 0.5)


def test_a_stop_in_the_delay_ends_the_repetition(host, monkeypatch):
    repetition = {"enabled": True, "maxRepeats": 3, "delay": 60_000}
    h = host({"main": [call("save", repetition=repetition)]})

    def sleep(seconds: float) -> None:
        h.sleep(seconds)
        if h.now > 2:
            h.gui.set_running(False)

    monkeypatch.setattr(gui_automation.time, "sleep", sleep)
    assert h.run("main") is False
    assert h.ran == ["press"]
    assert h.now < 3


def test_a_try_that_a_stop_cut_short_is_no_success(host):
    """The stop comes in the first action of the second try. What it skips would have failed."""
    repetition = {"enabled": True, "maxRepeats": 5, "untilSuccess": True}
    two = [{"id": i, "type": "KEY_PRESS", "config": {}} for i in ("x", "y")]
    h = host({"main": [call("two", repetition=repetition)], "two": two}, (True, False))
    execute = h.gui.action_executor.execute_action

    async def execute_action(action: Any) -> bool:
        if h.ran == ["x", "y"]:
            h.gui.set_running(False)
        return await execute(action)

    h.gui.action_executor.execute_action = execute_action
    assert h.run("main") is False
    assert h.ran == ["x", "y", "x"]


@pytest.mark.parametrize(
    ("config", "ends", "failing_run"),
    [
        ({}, (True,), 0),
        ({"repetition": {"enabled": True, "maxRepeats": 1}}, (True, True), 0),
        (
            {"repetition": {"enabled": True, "maxRepeats": 1, "untilSuccess": True}},
            (False, True),
            1,
        ),
    ],
)
def test_a_failed_part_of_the_called_workflow_still_shows(host, config, ends, failing_run):
    """The library reports a part of an action as a child, which can fail where the action
    does not. Only a failed try before a success is forgiven."""
    h = host({"main": [call("save", **config)]}, ends)
    tree = h.gui.execution_tree
    execute = h.gui.action_executor.execute_action

    async def execute_action(action: Any) -> bool:
        tree.start_action("part", "FIND")
        tree.end_action("part", success=len(h.ran) != failing_run)
        return await execute(action)

    h.gui.action_executor.execute_action = execute_action
    h.run("main")
    last = {node.id: node.status for _event, node in h.events}
    assert (last["call"], last["main"]) == ("failed",) * 2


@pytest.mark.parametrize(
    ("repetition", "error"),
    [
        ({"enabled": True}, "repetition.maxRepeats: is missing"),
        ({"enabled": True, "maxRepeats": -1}, "repetition.maxRepeats: should be 0 or more, not -1"),
        (
            {"enabled": True, "maxRepeats": "3"},
            "repetition.maxRepeats: should be a whole number, not '3'",
        ),
        (
            {"enabled": True, "maxRepeats": 1, "delay": 0.5},
            "repetition.delay: should be a whole number, not 0.5",
        ),
        (
            {"enabled": True, "maxRepeats": True},
            "repetition.maxRepeats: should be a whole number, not True",
        ),
        ([3], "repetition: should be an object"),
    ],
)
def test_a_repeat_that_cannot_be_followed_fails_with_the_reason(host, repetition, error):
    h = host({"main": [call("save", repetition=repetition)]})
    assert h.run("main") is False
    assert h.ran == []
    [failed] = [node for event, node in h.events if event == "action_failed"]
    assert failed.error == error


@pytest.mark.parametrize(
    "config", [{}, {"repetition": {"enabled": True, "maxRepeats": 1, "delay": 1000}}]
)
@pytest.mark.parametrize(
    "calls",
    [{"a": ["a"]}, {"a": ["b"], "b": ["a"]}, {"a": ["a", "a"]}],
    ids=["itself", "a-circle", "itself-twice"],
)
def test_workflows_that_call_each_other_for_ever_end(host, calls, config):
    after = {"id": "after", "type": "KEY_PRESS", "config": {}}
    h = host(
        {
            k: [*(call(w, f"{k}{n}", **config) for n, w in enumerate(v)), after]
            for k, v in calls.items()
        }
    )
    assert h.run("a") is False
    assert len(h.started()) == MAX_NESTED_WORKFLOWS
    # Nothing that comes after such a call runs, and no delay is waited for.
    assert h.ran == []
    assert h.slept == []
    # Every node has ended, and each call says why it failed.
    nodes = {id(node): node for _event, node in h.events}.values()
    assert {node.status for node in nodes} == {"failed"}
    assert all("nested more than" in n.error for n in nodes if n.node_type == "action")
    # The next run starts afresh.
    h.events.clear()
    assert h.run("save") is True
    [node] = [node for event, node in h.events if event == "workflow_started"]
    assert (node.id, node.metadata["is_inline"], node.get_depth()) == ("save", False, 1)


def test_a_hanging_run_does_not_pass_its_nesting_error_on(host):
    h = host({"a": [call("a")]})
    h.gui._workflow_depth = 1  # the stopped run, whose action has not ended
    assert h.run("a") is False
    h.gui.set_running(True)
    assert h.run("save") is True


def test_a_run_that_takes_too_long_says_so(monkeypatch):
    def run_coroutine_threadsafe(coroutine: Any, _loop: Any) -> Any:
        def result(timeout: float) -> bool:
            raise TimeoutError

        return SimpleNamespace(result=result)

    monkeypatch.setattr(asyncio, "run_coroutine_threadsafe", run_coroutine_threadsafe)
    events: list[tuple[Any, dict[str, Any]]] = []
    executor = SimpleNamespace(
        event_manager=SimpleNamespace(
            emit_log=lambda *_args: None, emit_event=lambda kind, data: events.append((kind, data))
        ),
        gui_automation=SimpleNamespace(
            reset_navigation_state=lambda: None,
            execute_workflow=lambda _id: None,
            set_running=lambda _running: None,
        ),
        executor_core=None,
        _get_or_create_async_loop=lambda: None,
        _stop_input_capture_for_execution=lambda: None,
    )
    QontinuiExecutor._run_workflow(executor, "main")
    [(kind, data)] = events
    assert kind == EventType.EXECUTION_COMPLETED
    assert data["success"] is False
    assert "10 minutes" in data["error"]


def test_the_tree_ends_the_innermost_of_two_transitions_with_one_id():
    tree = ExecutionTree()
    workflow = tree.start_workflow("main", "main")
    outer = tree.start_transition("t", "t")
    inner = tree.start_transition("t", "t")
    tree.end_transition("t", success=True)
    assert (tree.current, inner.status, outer.status) == (outer, "success", "running")
    tree.end_transition("t", success=True)
    assert (tree.current, outer.status) == (workflow, "success")


def test_workflows_nested_as_deep_as_is_allowed_run(host):
    names = [f"w{n}" for n in range(MAX_NESTED_WORKFLOWS - 1)] + ["save"]
    h = host({a: [call(b, f"{a}-call")] for a, b in zip(names, names[1:], strict=False)})
    assert h.run("w0") is True
    assert h.started() == names
