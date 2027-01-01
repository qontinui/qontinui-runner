"""One thing at a time: a run, a navigation, a single action or a load.

Whatever else is asked for is refused with a reason, and changes nothing. That goes on
until the library has returned from the last step, also after the end was announced.
"""

from __future__ import annotations

import json
import threading
from collections.abc import Callable
from typing import Any

import pytest
from run_harness import (
    PATIENCE_SECONDS,
    Blocker,
    Bridge,
    Wire,
    bridge_modules,
    configuration,
    label,
    step,
    verdict,
)

RESTART = "If it never does, restart the executor."


@pytest.fixture(scope="module")
def modules():
    with bridge_modules() as loaded:
        yield loaded


@pytest.fixture
def bridge(modules, tmp_path):
    bridge = Bridge(modules, Wire(), tmp_path)
    bridge.load(configuration(step("a", "Open"), step("b", "Save")))
    yield bridge
    bridge.close()


def load_another(bridge: Bridge) -> dict:
    return bridge.load(configuration(step("z", "Other")))


def navigate(bridge: Bridge) -> dict:
    return bridge.command("navigate_to_state", target_state_id="s2")


def traverse(bridge: Bridge) -> dict:
    return bridge.command("testing_traverse_to_state", target_state="s2")


def act(bridge: Bridge) -> dict:
    return bridge.command("execute_action", image_id="img")


COMMANDS = {
    "load": load_another,
    "start": Bridge.start,
    "navigate": navigate,
    "traverse": traverse,
    "act": act,
}

every_command = pytest.mark.parametrize("command", COMMANDS.values(), ids=COMMANDS.keys())


def in_background(call: Callable[[], Any]) -> threading.Thread:
    thread = threading.Thread(target=call)
    thread.start()
    return thread


def refused(answer: dict) -> str:
    assert answer["success"] is False, answer
    return answer["error"]


@every_command
def test_nothing_else_is_done_during_a_run(bridge, command):
    bridge.navigation.open_state = lambda _name: pytest.fail("it navigated")
    first = bridge.blocker("a")
    loaded = bridge.executor.gui_automation
    bridge.start()
    first.wait_entered()

    assert refused(command(bridge)) == "A run is already on."

    assert bridge.executor.gui_automation is loaded
    first.release.set()
    assert verdict(bridge.only_end()) == ("completed", True)
    assert bridge.library.done == ["a", "b"]


@every_command
def test_nothing_else_is_done_until_the_last_step_has_returned(bridge, command):
    bridge.navigation.open_state = lambda _name: {"success": True}
    bridge.executor.stop_grace_seconds = 0.05
    hangs = bridge.blocker("a")
    bridge.start()
    hangs.wait_entered()
    bridge.command("stop")
    bridge.wait_end()

    why = refused(command(bridge))
    assert why == f"The last step of the previous run has not returned yet. {RESTART}"

    hangs.release.set()
    bridge.settle()
    assert command(bridge)["success"]
    bridge.settle()


@every_command
def test_nothing_else_is_done_during_a_navigation(bridge, command):
    on_its_way = Blocker()
    bridge.navigation.open_state = lambda _name: on_its_way() and {"success": True}
    loaded = bridge.executor.gui_automation
    navigation = in_background(lambda: navigate(bridge))
    on_its_way.wait_entered()

    assert refused(command(bridge)) == "A navigation is still on."

    assert bridge.executor.gui_automation is loaded
    assert bridge.command("status")["is_running"] is True
    on_its_way.release.set()
    navigation.join(PATIENCE_SECONDS)
    assert bridge.command("status")["is_running"] is False
    bridge.navigation.open_state = lambda _name: {"success": True}
    assert command(bridge)["success"]
    bridge.settle()


@every_command
def test_nothing_else_is_done_during_a_single_action(bridge, command, monkeypatch):
    clicks = Blocker()
    monkeypatch.setattr(bridge.library, "steps", AnyStep(clicks))
    action = in_background(lambda: act(bridge))
    clicks.wait_entered()

    assert refused(command(bridge)) == "A single action is still on."

    clicks.release.set()
    action.join(PATIENCE_SECONDS)
    bridge.navigation.open_state = lambda _name: {"success": True}
    assert command(bridge)["success"]
    bridge.settle()


def test_a_single_action_that_hangs_is_given_up_and_still_holds_the_next(bridge, monkeypatch):
    clicks = Blocker()
    monkeypatch.setattr(bridge.library, "steps", AnyStep(clicks))
    bridge.gives_up_after(monkeypatch, clicks.wait_entered)

    assert refused(act(bridge)) == "CLICK on img was not done after 2 minutes."
    assert refused(bridge.start()) == (
        f"The last step of the previous single action has not returned yet. {RESTART}"
    )

    clicks.release.set()
    bridge.settle()
    assert bridge.start()["success"] is True
    bridge.only_end()


def test_a_single_action_given_up_before_its_turn_is_never_done(bridge):
    bridge.executor.action_limit_seconds = 0.05
    holds = Blocker()  # Something else holds the bridge's loop
    loop = bridge.executor._get_or_create_async_loop()
    loop.call_soon_threadsafe(holds)
    holds.wait_entered()

    assert refused(act(bridge)) == "CLICK on img was not done after 0.05 seconds."
    # It may still be waiting for its turn, so nothing else begins.
    assert refused(bridge.start()) == (
        f"The last step of the previous single action has not returned yet. {RESTART}"
    )

    holds.release.set()
    bridge.settle()
    assert bridge.start()["success"] is True
    assert verdict(bridge.only_end()) == ("completed", True)
    assert bridge.library.done == ["a", "b"]


def test_a_navigation_that_is_given_up_still_holds_the_next(bridge, monkeypatch):
    hangs = bridge.blocker("a")
    bridge.navigation.open_state = lambda _name: bridge.executor.execute_workflow("wf")
    with monkeypatch.context() as limited:
        bridge.gives_up_after(limited, hangs.wait_entered)
        assert navigate(bridge)["success"] is False

    why = refused(navigate(bridge))
    assert why == f"The last step of the previous navigation has not returned yet. {RESTART}"

    hangs.release.set()
    bridge.settle()
    assert navigate(bridge)["success"] is True


def test_a_thread_of_the_librarys_own_counts_for_the_navigation_that_is_on(bridge):
    hangs = bridge.blocker("a")

    def open_state(_name: str) -> dict:
        # A new thread does not say what it is a part of.
        in_background(lambda: bridge.executor.execute_workflow("wf"))
        hangs.wait_entered()
        return {"success": True}

    bridge.navigation.open_state = open_state
    assert navigate(bridge)["success"] is True

    why = refused(bridge.start())
    assert why == f"The last step of the previous navigation has not returned yet. {RESTART}"

    hangs.release.set()
    bridge.settle()
    assert bridge.library.done == ["a"], "nothing can stop it any more, so it must not go on"


def test_a_stop_reaches_a_single_action(bridge, monkeypatch):
    clicks = Blocker()
    monkeypatch.setattr(bridge.library, "steps", AnyStep(clicks))
    action = in_background(lambda: act(bridge))
    clicks.wait_entered()

    bridge.command("stop")

    assert bridge.executor._last_work.over
    clicks.release.set()
    action.join(PATIENCE_SECONDS)


def test_a_transition_of_the_run_itself_is_never_refused(bridge):
    bridge.load(
        configuration(
            step("go", "Go", "GO_TO_STATE"),
            workflows=[{"id": "way", "name": "Way", "actions": [step("w1")]}],
        )
    )
    answers = bridge.navigates("go", "way")
    bridge.start()
    assert verdict(bridge.only_end()) == ("completed", True)
    assert answers == [{"success": True}]


def test_a_load_during_a_run_leaves_the_run_as_it_was(bridge, tmp_path):
    first = bridge.blocker("a")
    bridge.start()
    first.wait_entered()
    other = tmp_path / "other.json"
    other.write_text(json.dumps(configuration(step("z", "Other"))), encoding="utf-8")

    params = {"config_path": str(other)}
    answer = bridge.executor.handle_command({"command": "load", "params": params})

    assert answer == {"success": False, "error": "A run is already on."}
    first.release.set()
    assert verdict(bridge.only_end()) == ("completed", True)
    assert bridge.library.done == ["a", "b"]
    assert len([m for m in bridge.wire.messages if label(m) == "config_loaded"]) == 1


class AnyStep(dict):
    """Every step of the library does the same."""

    def __init__(self, does: Callable[[], bool]) -> None:
        super().__init__()
        self._does = does

    def get(self, _step_id: str, _default: Any = None) -> Callable[[], bool]:
        return self._does
