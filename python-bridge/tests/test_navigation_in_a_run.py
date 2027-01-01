"""A step that navigates: the library hands a transition's workflow back to the bridge.

The library calls ``execute_workflow`` on the thread its step runs on and waits for the
answer there. A stand-in step does the same here (``Bridge.navigates``);
``test_navigation_by_the_library.py`` makes the call through the library itself.
"""

from __future__ import annotations

import json
import threading
import time
from unittest.mock import MagicMock

import pytest
from run_harness import (
    PATIENCE_SECONDS,
    Blocker,
    Bridge,
    Wire,
    bridge_modules,
    configuration,
    label,
    run_number,
    step,
    verdict,
)


@pytest.fixture(scope="module")
def modules():
    with bridge_modules() as loaded:
        yield loaded


@pytest.fixture
def bridge(modules, tmp_path):
    bridge = Bridge(modules, Wire(), tmp_path)
    yield bridge
    bridge.close()


def go(step_id: str, state: str) -> dict:
    return step(step_id, f"Go to {state}", "GO_TO_STATE", stateIds=[state])


def workflow(workflow_id: str, *steps: dict) -> dict:
    return {"id": workflow_id, "name": workflow_id.title(), "actions": list(steps)}


def shop(*more: dict) -> dict:
    """Opens, goes to the cart by the workflow ``way``, and closes."""
    way = workflow("way", step("w1", "Open menu"), step("w2", "Choose cart"))
    return configuration(
        step("a", "Open"), go("go", "s2"), step("c", "Close"), workflows=[*more, way]
    )


def test_a_transition_workflow_runs_to_its_end_inside_the_run(bridge):
    bridge.load(shop())
    answers = bridge.navigates("go", "way")
    # As the runner asks for it
    params = {"workflow_id": "wf", "run_number": "run-1"}
    bridge.executor.handle_command({"command": "start", "params": params})

    assert verdict(bridge.only_end()) == ("completed", True)
    assert answers == [{"success": True}]
    assert bridge.library.done == ["a", "w1", "w2", "go", "c"]
    assert [run_number(s) for s in bridge.steps()] == ["run-1"] * 5


def test_a_transition_inside_a_transition_runs_to_its_end(bridge):
    bridge.load(
        configuration(
            go("go", "s1"),
            workflows=[
                workflow("way", step("w1"), go("further", "s2"), step("w2")),
                workflow("further-way", step("f1"), go("furthest", "s3")),
                workflow("furthest-way", step("x1")),
            ],
        )
    )
    bridge.navigates("go", "way")
    bridge.navigates("further", "further-way")
    bridge.navigates("furthest", "furthest-way")
    bridge.start()

    assert verdict(bridge.only_end()) == ("completed", True)
    assert bridge.library.done == ["w1", "f1", "x1", "furthest", "further", "w2", "go"]


def test_a_transition_workflow_that_fails_fails_the_step_that_navigates(bridge):
    bridge.load(shop())
    answers = bridge.navigates("go", "way")
    bridge.library.steps["w1"] = lambda: False
    bridge.start()

    end = bridge.only_end()
    assert verdict(end) == ("failed", False)
    assert "'Go to s2' (GO_TO_STATE), failed" in end["reason"]
    assert answers == [{"success": False}]


def test_a_stop_during_a_transition_workflow_ends_the_run_once(bridge):
    bridge.load(shop())
    bridge.navigates("go", "way")
    first = bridge.blocker("w1")
    bridge.start()
    first.wait_entered()

    bridge.command("stop")
    first.release.set()

    end = bridge.only_end()
    assert verdict(end) == ("cancelled", False)
    assert "was not finished" not in end["reason"]
    assert bridge.library.done == ["a", "w1", "go"]


def test_a_transition_workflow_has_time_to_return_after_a_stop(bridge, monkeypatch):
    bridge.load(shop())
    answers = bridge.navigates("go", "way")
    first = bridge.blocker("w1")
    waits = bridge.modules.executor.wait

    def wait(asked: list, timeout: float):
        if timeout == bridge.executor.stop_grace_seconds:
            first.release.set()
        return waits(asked, timeout=timeout)

    monkeypatch.setattr(bridge.modules.executor, "wait", wait)
    bridge.start()
    first.wait_entered()

    bridge.command("stop")

    assert verdict(bridge.only_end()) == ("cancelled", False)
    assert answers == [{"success": False}], "it returned by itself and was not given up"


def test_a_transition_workflow_that_hangs_is_given_up_once_the_run_is_over(bridge):
    bridge.load(shop())
    answers = bridge.navigates("go", "way")
    bridge.executor.stop_grace_seconds = 0.05
    hangs = bridge.blocker("w1")
    bridge.start()
    hangs.wait_entered()

    bridge.command("stop")

    assert "was not finished" in bridge.wait_end()["reason"]
    bridge.wait_until(lambda: "go" in bridge.library.done, "the navigating step to return")
    assert answers == [
        {"success": False, "error": "The run ended before the workflow 'way' was done."}
    ]
    # Given up is not returned: the library is still inside the step.
    assert bridge.start()["success"] is False
    hangs.release.set()
    bridge.settle()
    assert bridge.library.done == ["a", "go", "w1"]
    assert bridge.start()["success"] is True
    bridge.wait_end(2)


def test_a_given_up_transition_workflow_does_not_start_later(bridge):
    bridge.load(shop())
    bridge.executor.workflow_limit_seconds = 0.05
    answers: list[dict] = []

    def open_state(_name: str) -> dict:
        answers.append(bridge.executor.execute_workflow("way"))
        return answers[-1]

    bridge.navigation.open_state = open_state
    # Something else holds the bridge's loop, so the workflow cannot start yet.
    holds = Blocker()
    loop = bridge.executor._get_or_create_async_loop()
    loop.call_soon_threadsafe(holds)
    holds.wait_entered()

    answer = bridge.command("navigate_to_state", target_state_id="s2")
    assert answer["success"] is False
    assert answers == [
        {"success": False, "error": "The workflow 'way' was not done after 0.05 seconds."}
    ]

    holds.release.set()
    passed = threading.Event()
    loop.call_soon_threadsafe(lambda: loop.call_soon(passed.set))
    assert passed.wait(PATIENCE_SECONDS)
    bridge.settle()
    assert bridge.library.done == []


def test_a_given_up_transition_workflow_starts_no_further_step(bridge, monkeypatch):
    bridge.load(configuration(workflows=[workflow("way", step("w1"), step("w2"))]))
    # The limit is reached in the pause between the two steps.
    pause = Blocker()
    clock = MagicMock(wraps=time, sleep=lambda _seconds: pause())
    monkeypatch.setattr(bridge.modules.gui, "time", clock)
    bridge.gives_up_after(monkeypatch, pause.wait_entered)
    answers: list[dict] = []

    def open_state(_name: str) -> dict:
        answers.append(bridge.executor.execute_workflow("way"))
        # The library is still on its way when the pause is over.
        pause.release.set()
        bridge.executor._last_work.wait_returned(PATIENCE_SECONDS)
        return answers[-1]

    bridge.navigation.open_state = open_state

    assert bridge.command("navigate_to_state", target_state_id="s2")["success"] is False
    assert answers == [
        {"success": False, "error": "The workflow 'way' was not done after 10 minutes."}
    ]
    bridge.settle()
    assert bridge.library.done == ["w1"]


def test_a_workflow_that_is_given_up_is_closed_in_the_tree(bridge, monkeypatch):
    bridge.load(shop())
    hangs = bridge.blocker("w1")
    bridge.gives_up_after(monkeypatch, hangs.wait_entered)
    bridge.navigation.open_state = lambda _name: bridge.executor.execute_workflow(
        "way", {"transition_id": "t1", "transition_name": "Outgoing Transition"}
    )

    assert bridge.command("navigate_to_state", target_state_id="s2")["success"] is False

    # The navigation fails too, and says so for itself.
    text = bridge.modules.gui.GIVEN_UP
    for event in ("action_failed", "workflow_failed", "transition_failed"):
        bridge.wire.wait_for(lambda m, e=event: label(m) == e and text in json.dumps(m), event)
    assert bridge.executor.execution_tree.current.status == "failed", "the tree was not left"
    hangs.release.set()


def test_steps_use_a_thread_that_is_free_before_a_new_one(bridge):
    # The library opens a connection to the screen for each thread and never closes it.
    on: set[int] = set()

    def looks() -> bool:
        on.add(threading.get_ident())
        return True

    steps = [step(f"s{n}") for n in range(30)]
    bridge.load(configuration(*steps, go("go", "s2"), workflows=[workflow("way", step("w1"))]))
    for n in range(30):
        bridge.library.steps[f"s{n}"] = looks
    bridge.library.steps["w1"] = looks
    bridge.navigates("go", "way")
    bridge.start()

    assert verdict(bridge.only_end()) == ("completed", True)
    assert len(on) == 2, "one for the steps, one more inside the step that navigates"
