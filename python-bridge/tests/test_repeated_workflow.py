"""A ``RUN_WORKFLOW`` runs the workflow it calls as often as its ``repetition`` says, and
workflows that call each other without an end stop.

The library's actions are replaced. Calls inside a LOOP or an IF are made by the library
and are not covered here."""

import asyncio
from types import SimpleNamespace
from typing import Any

import pytest
from run_harness import Bridge, Wire, bridge_modules, configuration, step, verdict

import gui_automation
from execution_tree import ExecutionTree
from gui_automation import MAX_NESTED_WORKFLOWS, GUIAutomation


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


def test_calls_one_after_another_are_not_nested(host):
    """However many: more than may be nested in each other."""
    h = host({"main": [call("save", repetition={"enabled": True, "maxRepeats": 60})]})
    assert h.run("main") is True
    assert h.ran == ["press"] * 61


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
    """A part of an action can be a child in the tree, which can fail where the action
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


@pytest.mark.parametrize("name", ["repetition", "workflowRepetition"])
@pytest.mark.parametrize(
    ("repetition", "error"),
    [
        ({"enabled": True}, ".maxRepeats: is missing."),
        ({"enabled": True, "maxRepeats": -1}, ".maxRepeats: should be a whole number, 0 or more."),
        ({"enabled": True, "maxRepeats": "3"}, ".maxRepeats: should be a whole number, 0 or more."),
        (
            {"enabled": True, "maxRepeats": 1, "delay": 0.5},
            ".delay: should be a whole number, 0 or more.",
        ),
        (
            {"enabled": True, "maxRepeats": True},
            ".maxRepeats: should be a whole number, 0 or more.",
        ),
        ([3], ": should be an object."),
    ],
)
def test_a_repeat_that_cannot_be_followed_fails_with_the_reason(host, name, repetition, error):
    h = host({"main": [call("save", **{name: repetition})]})
    assert h.run("main") is False
    assert h.ran == []
    [failed] = [node for event, node in h.events if event == "action_failed"]
    assert failed.error == name + error


def test_a_value_that_cannot_be_followed_is_not_logged(host):
    h = host({"main": [call("save", repetition={"enabled": True, "maxRepeats": "hunter2"})]})
    assert h.run("main") is False
    assert h.errors
    assert not any("hunter2" in text for text in h.errors)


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


def test_workflows_without_an_end_fail_nothing_that_is_on_at_the_same_time(host):
    """A stopped run whose last step hangs, or a navigation: both can be on beside a run."""
    hang = {"id": "hang", "type": "KEY_PRESS", "config": {}}
    h = host({"slow": [hang, call("save", "after")], "a": [call("a", "again")]})
    execute = h.gui.action_executor.execute_action

    async def scenario() -> None:
        entered, release = asyncio.Event(), asyncio.Event()

        async def execute_action(action: Any) -> bool:
            if action.id == "hang":
                entered.set()
                await release.wait()
            return await execute(action)

        h.gui.action_executor.execute_action = execute_action
        slow = asyncio.create_task(h.gui.execute_workflow("slow"))
        await entered.wait()
        # A tree each, as it cannot tell two that are on at once apart.
        tree, h.gui.execution_tree = h.gui.execution_tree, ExecutionTree()
        assert await h.gui.execute_workflow("a") is False
        h.gui.execution_tree = ExecutionTree()
        assert await h.gui.execute_workflow("save") is True
        h.gui.execution_tree = tree
        release.set()
        assert await slow is True

    asyncio.run(scenario())
    assert h.ran == ["press", "hang", "press"]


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


# The same through the bridge's own commands, where a run says when it is over.


@pytest.fixture(scope="module")
def modules():
    with bridge_modules() as loaded:
        yield loaded


@pytest.fixture
def bridge(modules, tmp_path):
    bridge = Bridge(modules, Wire(), tmp_path)
    yield bridge
    bridge.close()


def calling(**repetition: Any) -> dict[str, Any]:
    """A configuration whose run calls the workflow ``save``, which has one step."""
    repeat = step(
        "call",
        "Save all",
        "RUN_WORKFLOW",
        workflowId="save",
        repetition=dict(repetition, enabled=True),
    )
    save = {"id": "save", "name": "Save", "actions": [step("press", "Press")]}
    return configuration(repeat, workflows=[save])


def test_a_run_repeats_a_called_workflow_and_completes(bridge):
    bridge.load(calling(maxRepeats=3, delay=1))
    bridge.start()
    assert verdict(bridge.only_end()) == ("completed", True)
    assert bridge.library.done == ["press"] * 4


def test_a_run_whose_second_try_succeeds_completes(bridge):
    tries = iter([False, True])
    bridge.library.steps["press"] = lambda: next(tries)
    bridge.load(calling(maxRepeats=5, untilSuccess=True))
    bridge.start()
    assert verdict(bridge.only_end()) == ("completed", True)
    assert bridge.library.done == ["press"] * 2


def test_a_stop_in_the_delay_cancels_the_run(bridge):
    press = bridge.blocker("press")
    bridge.load(calling(maxRepeats=3, delay=3_600_000))
    bridge.start()
    press.wait_entered()
    press.release.set()
    bridge.wire.wait_for(
        lambda m: m.get("event_type") == "workflow_completed", "the end of the first try"
    )
    bridge.command("stop")
    assert verdict(bridge.only_end()) == ("cancelled", False)
    assert bridge.library.done == ["press"]


def test_the_limit_of_a_run_ends_the_delay(bridge):
    bridge.load(calling(maxRepeats=3, delay=3_600_000))
    # Long enough for a busy computer to get through the first try.
    bridge.start(max_duration_seconds=3)
    assert verdict(bridge.only_end()) == ("timeout", False)
    assert bridge.library.done == ["press"]


def test_a_run_that_nesting_cut_short_says_so_and_not_what_failed_before(bridge):
    """Its remaining steps are skipped, so it did not go on to the last one."""
    bridge.library.steps["one"] = lambda: False
    again = [step("again", "Again", "RUN_WORKFLOW", workflowId="loop")]
    bridge.load(
        configuration(
            step("one", "One"),
            step("two", "Two", "RUN_WORKFLOW", workflowId="loop"),
            step("three", "Three"),
            workflows=[{"id": "loop", "name": "Loop", "actions": again}],
        )
    )
    bridge.start()
    end = bridge.only_end()
    assert verdict(end) == ("failed", False)
    assert end["reason"].startswith("Workflows are nested more than 50 deep: 'loop'")
    assert bridge.library.done == ["one"]


def test_a_run_of_workflows_without_an_end_says_why_it_failed_and_the_next_one_runs(bridge):
    again = step("again", "Again", "RUN_WORKFLOW", workflowId="wf")
    save = {"id": "save", "name": "Save", "actions": [step("press", "Press")]}
    bridge.load(configuration(again, workflows=[save]))
    bridge.start()
    end = bridge.only_end()
    assert verdict(end) == ("failed", False)
    assert "nested more than 50 deep" in end["reason"]
    bridge.start("save")
    assert verdict(bridge.wait_end(2)) == ("completed", True)
