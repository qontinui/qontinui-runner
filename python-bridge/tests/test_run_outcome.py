"""A run has one end, and the end says what happened.

Drives the real ``start_execution``, ``stop_execution`` and ``execute_workflow`` through
the bridge's commands; only the library's action executor is a stand-in (``run_harness``).
"""

from __future__ import annotations

import threading

import pytest
from run_harness import (
    PATIENCE_SECONDS,
    Bridge,
    Wire,
    bridge_modules,
    configuration,
    label,
    run_number,
    step,
    verdict,
)

THREE_STEPS = (step("a", "Open"), step("b", "Save"), step("c", "Close"))


@pytest.fixture(scope="module")
def modules():
    with bridge_modules() as loaded:
        yield loaded


@pytest.fixture
def bridge(modules, tmp_path):
    bridge = Bridge(modules, Wire(), tmp_path)
    yield bridge
    bridge.close()


def fail(text: str):
    def failing_step() -> bool:
        raise RuntimeError(text)

    return failing_step


def test_a_run_that_carried_out_every_step_is_completed(bridge):
    bridge.load(configuration(*THREE_STEPS))

    assert bridge.start(run_number="run-1")["success"] is True

    end = bridge.only_end()
    assert bridge.library.done == ["a", "b", "c"]
    assert verdict(end) == ("completed", True)
    assert end.get("reason") is None
    assert end.get("run_number") == "run-1"
    assert end["workflow_id"] == "wf"
    assert isinstance(end["ended_at"], float)


def test_an_error_while_setting_up_ends_the_run_as_failed(bridge):
    bridge.load(configuration(*THREE_STEPS))
    bridge.state_executor.initialize.side_effect = RuntimeError("state 'Home' is unknown")

    bridge.start()

    end = bridge.only_end()
    assert verdict(end) == ("failed", False)
    assert end.get("reason") == "state 'Home' is unknown."
    assert bridge.library.done == []


def test_a_stopped_run_ends_once_as_cancelled(bridge):
    bridge.load(configuration(*THREE_STEPS))
    second = bridge.blocker("b")
    bridge.start()
    second.wait_entered()

    bridge.command("stop")
    bridge.command("stop")
    second.release.set()

    end = bridge.only_end()
    assert verdict(end) == ("cancelled", False)
    assert end.get("reason") == "Stopped by the user after step 2."
    assert bridge.library.done == ["a", "b"]


def test_a_stopped_run_does_not_come_back_when_the_next_one_starts(bridge):
    bridge.load(
        configuration(
            *THREE_STEPS,
            workflows=[{"id": "next", "name": "Next", "actions": [step("n1"), step("n2")]}],
        )
    )
    bridge.executor.stop_grace_seconds = 0.05
    first = bridge.blocker("a")
    bridge.start(run_number="run-1")
    first.wait_entered()
    bridge.command("stop")
    assert bridge.wait_end().get("run_number") == "run-1"

    refused = bridge.start("next", run_number="run-2")
    assert refused["success"] is False
    assert "has not returned" in refused.get("error", "")

    first.release.set()
    bridge.settle()
    assert bridge.start("next", run_number="run-3")["success"] is True
    assert bridge.wait_end(2).get("status") == "completed"
    bridge.settle()

    assert bridge.library.done == ["a", "n1", "n2"]
    assert [e.get("run_number") for e in bridge.ends()] == ["run-1", "run-3"]


def test_a_failed_step_ends_the_run_as_failed_and_is_named(bridge):
    bridge.load(
        configuration(
            step("a", "Open"),
            step("in", "Log in", "RUN_WORKFLOW", workflowId="login"),
            step("c", "Close"),
            workflows=[
                {
                    "id": "login",
                    "name": "Login",
                    "actions": [step("x", "Name"), step("y", "Send", "SHELL"), step("z", "Wait")],
                }
            ],
        )
    )
    bridge.library.steps["y"] = fail("Command exited with code 3")
    bridge.library.steps["z"] = fail("too late to matter")
    bridge.library.steps["c"] = fail("too late to matter")

    bridge.start()

    end = bridge.only_end()
    assert verdict(end) == ("failed", False)
    assert end.get("reason") == (
        "Step 5, 'Log in' (RUN_WORKFLOW), failed: In it, step 3, 'Send' (SHELL), failed: "
        "Command exited with code 3. The run went on to its last step."
    )
    assert bridge.library.done == ["a", "x", "y", "z", "c"]
    named = {s.get("step_number"): s["node"]["metadata"].get("action_name") for s in bridge.steps()}
    assert (named[3], named[5]) == ("Send", "Log in")


def test_the_limit_ends_the_run_as_timeout_and_is_named(bridge):
    bridge.load(configuration(*THREE_STEPS))
    bridge.executor.stop_grace_seconds = 0.05
    bridge.blocker("a")

    bridge.start(max_duration_seconds=0.2)

    end = bridge.only_end()
    assert verdict(end) == ("timeout", False)
    assert end.get("reason").startswith("Stopped at the limit of 0.2 seconds for one run")
    assert "pauses count" in end.get("reason")
    # On a slow machine the limit can come before the first step.
    assert set(bridge.library.done) <= {"a"}


def test_an_unknown_workflow_ends_the_run_as_failed(bridge):
    bridge.load(configuration(*THREE_STEPS))

    bridge.start("nowhere")

    end = bridge.only_end()
    assert verdict(end) == ("failed", False)
    assert end.get("reason") == "The configuration has no workflow 'nowhere'."


def test_a_run_without_an_action_executor_fails(bridge):
    bridge.modules.core.StateExecutor.side_effect = RuntimeError("no display")
    bridge.load(configuration(*THREE_STEPS))

    bridge.start()

    end = bridge.only_end()
    assert verdict(end) == ("failed", False)
    assert end.get("reason").startswith("No step was carried out: ")
    assert "no display" in end.get("reason")
    assert [label(s) for s in bridge.steps()] == ["action_failed"] * 3
    assert all("no display" in s["node"]["error"] for s in bridge.steps())


def test_a_long_step_does_not_hold_the_end_back(bridge):
    bridge.load(configuration(*THREE_STEPS))
    bridge.executor.stop_grace_seconds = 0.05
    second = bridge.blocker("b")
    bridge.start(run_number="run-1")
    second.wait_entered()

    bridge.command("stop")

    end = bridge.wait_end()
    assert not second.release.is_set()
    assert verdict(end) == ("cancelled", False)
    assert end.get("reason").startswith("Stopped by the user after step 1. ")
    assert "0.05 seconds later" in end.get("reason")
    assert bridge.command("status")["is_running"] is False

    assert bridge.only_end() == end
    late = bridge.steps()[-1]
    assert late["node"]["id"] == "b"
    assert run_number(late) == "run-1"


def test_a_refused_start_says_why(bridge):
    unloaded = bridge.start()
    assert unloaded["success"] is False
    assert unloaded.get("error", "") == "No configuration is loaded."

    not_loaded = bridge.command("load", config_path=str(bridge.folder / "missing.json"))
    assert not_loaded["success"] is False
    assert "missing.json" in not_loaded.get("error", "")
    after_failure = bridge.start()
    assert "No configuration is loaded. The last one could not be loaded: " in after_failure.get(
        "error", ""
    )
    assert "missing.json" in after_failure.get("error", "")

    bridge.load(configuration(*THREE_STEPS))
    first = bridge.blocker("a")
    assert bridge.start(run_number="run-1")["success"] is True
    first.wait_entered()
    second = bridge.start(run_number="run-2")
    assert second["success"] is False
    assert second.get("error", "") == "A run is already on."

    first.release.set()
    assert bridge.only_end().get("run_number") == "run-1"


def test_the_start_is_announced_before_the_first_step(bridge, monkeypatch):
    bridge.load(configuration(*THREE_STEPS))
    really_start = threading.Thread.start

    def start_and_let_it_go_first(thread: threading.Thread) -> None:
        """The order that chance allows and that hurts: the new thread runs at once."""
        starting = threading.current_thread()
        really_start(thread)
        if starting is threading.main_thread():
            bridge.wire.wait_for(lambda m: label(m) == "action_started", "the first step")

    monkeypatch.setattr(threading.Thread, "start", start_and_let_it_go_first)
    bridge.start(
        run_number="run-1",
        run_type="qa_test",
        max_duration_seconds=30,
        initial_state_ids=["s1"],
    )
    bridge.only_end()

    told = [label(m) for m in bridge.wire.messages]
    assert told.index("execution_started") < told.index("workflow_started")
    start = next(m for m in bridge.wire.messages if label(m) == "execution_started")["data"]
    assert isinstance(start.pop("started_at"), float)
    assert isinstance(start.pop("timestamp"), float)
    assert start == {
        "run_number": "run-1",
        "workflow_id": "wf",
        "workflow_name": "Check out",
        "project_id": "project-1",
        "run_type": "qa_test",
        "execution_mode": "real",
        "states_total": 2,
        "transitions_total": 1,
        "max_duration_seconds": 30,
        "initial_state_ids": ["s1"],
    }


def test_every_event_of_a_run_carries_its_number(bridge):
    bridge.load(configuration(*THREE_STEPS))

    def step_with_a_look() -> bool:
        bridge.look("Save button", found=True)
        # A repetition count of the library's own that has the same name.
        bridge.library.context.emit_event("workflow_started", {"run_number": 1})
        return True

    bridge.library.steps["b"] = step_with_a_look
    before = len(bridge.wire.messages)
    bridge.start()
    bridge.only_end()

    told = bridge.wire.messages
    first = next(i for i, m in enumerate(told) if label(m) == "execution_started")
    last = next(i for i, m in enumerate(told) if label(m) == "execution_completed")
    assert before <= first < last
    number = run_number(told[first])
    assert number
    assert {label(m) for m in told[first : last + 1]} >= {
        "log",
        "image_recognition",
        "action_execution",
        "workflow_started",
        "workflow_completed",
        "action_started",
        "action_completed",
    }
    assert [label(m) for m in told[first : last + 1] if run_number(m) != number] == []
    assert bridge.wire.broken == []
    assert [s.get("step_number") for s in bridge.steps()] == [1, 2, 3]
    in_order = [m["sequence"] for m in told if "sequence" in m]
    assert in_order == sorted(set(in_order))


def test_a_step_that_fails_without_raising_says_why(bridge):
    secret = "hunter2 is the password"
    invalid = (
        "Validation failed: 1 validation error for TypeActionConfig\n"
        "text.value\n"
        f"  Input should be a valid list [type=list_type, input_value='{secret}', "
        "input_type=str]\n"
        "    For further information visit https://errors.pydantic.dev/2/v/list_type"
    )
    bridge.load(
        configuration(
            step("silent", "Silent"),
            step("invalid", "Invalid", "TYPE", text=secret),
            step("quoting", "Quoting", "TYPE", text=secret),
        )
    )
    bridge.library.steps["silent"] = lambda: False
    bridge.library.steps["invalid"] = fail(invalid)
    bridge.library.steps["quoting"] = fail(f"cannot type '{secret}' here")

    bridge.start()

    end = bridge.only_end()
    assert verdict(end) == ("failed", False)
    assert end.get("reason") == (
        "Step 1, 'Silent' (CLICK), failed: The step did not succeed and gave no reason. "
        "The run went on to its last step."
    )
    silent, unreadable, quoting = (s["node"]["error"] for s in bridge.steps())
    assert silent == "The step did not succeed and gave no reason."
    assert unreadable == "The setting 'text.value' is missing or not valid."
    assert quoting == "cannot type '…' here."


def test_a_step_whose_image_is_not_found_says_so(bridge):
    bridge.load(configuration(step("find", "Find it", "FIND"), step("c", "Close")))

    def look_twice() -> bool:
        bridge.look("Logo", found=True)
        bridge.look("Save button", found=False)
        return False

    bridge.library.steps["find"] = look_twice

    bridge.start()

    end = bridge.only_end()
    assert verdict(end) == ("failed", False)
    text = "The image 'Save button' was not found on the screen."
    assert end.get("reason").startswith(f"Step 1, 'Find it' (FIND), failed: {text}")
    assert bridge.steps()[0]["node"]["error"] == text


def test_a_navigation_outside_a_run_still_carries_out_its_steps_and_can_be_stopped(bridge):
    bridge.load(configuration(*THREE_STEPS))
    # The library navigates by handing a transition's workflow back to the bridge.
    bridge.navigation.open_states = lambda _names, _monitor: bridge.executor.execute_workflow(
        "wf", {"transition_id": "t1", "transition_name": "Outgoing Transition"}
    )

    assert bridge.command("navigate_to_state", target_state_id="Cart")["success"] is True
    assert bridge.library.done == ["a", "b", "c"]

    bridge.library.done.clear()
    second = bridge.blocker("b")
    navigation = threading.Thread(
        target=bridge.command, args=("navigate_to_state",), kwargs={"target_state_id": "Cart"}
    )
    navigation.start()
    second.wait_entered()
    bridge.command("stop")
    second.release.set()
    navigation.join(PATIENCE_SECONDS)
    assert not navigation.is_alive()

    assert bridge.library.done == ["a", "b"]
    # `stop` answers a run; no run was on, so there is none to end and none to name.
    assert [m for m in bridge.wire.messages if label(m) == "execution_started"] == []
    assert [m for m in bridge.steps() if run_number(m) is not None] == []
    assert all(e.get("run_number") is None for e in bridge.ends())
