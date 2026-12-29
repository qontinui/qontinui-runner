"""What a run's end says case by case, and what happens when several ends compete."""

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
    step,
    verdict,
)

from run_outcome import Run, duration
from step_failure import MAX_TEXT, NO_REASON, Step, StepFailure, plain

GRACE = 10.0


@pytest.fixture(scope="module")
def modules():
    with bridge_modules() as loaded:
        yield loaded


@pytest.fixture
def bridge(modules, tmp_path):
    bridge = Bridge(modules, Wire(), tmp_path)
    yield bridge
    bridge.close()


def ended_run(*failed: bool, succeeded: bool = True) -> Run:
    """A run whose steps have ended, each failed or not."""
    run = Run("n", "wf")
    for has_failed in failed:
        number = run.end_step()
        if has_failed:
            run.note_failure(StepFailure(number, f"S{number}", "CLICK", "It broke."))
    run.work_done(succeeded)
    return run


# -- the rules -----------------------------------------------------------------


def test_what_comes_first_decides():
    stopped = Run("n", "wf")
    assert stopped.request_stop() is True
    stopped.work_done(succeeded=True, problem="too late")
    assert stopped.outcome(GRACE) == (
        "cancelled",
        "Stopped by the user before its first step had ended.",
    )

    done = ended_run(False)
    assert done.request_stop() is False
    assert done.outcome(GRACE) == ("completed", None)

    late = Run("n", "wf", limit_seconds=0.0)
    late.wait_over()
    assert late.request_stop() is False
    assert late.outcome(GRACE).status == "timeout"


def test_exactly_one_of_many_competing_ends_wins():
    run = Run("n", "wf")
    together = threading.Barrier(8)
    won: list[bool] = []

    def stop() -> None:
        together.wait()
        won.append(run.request_stop())

    threads = [threading.Thread(target=stop) for _ in range(8)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    assert sorted(won) == [False] * 7 + [True]


def test_a_failure_in_the_last_step_does_not_claim_the_run_went_on():
    assert ended_run(False, True).outcome(GRACE) == (
        "failed",
        "Step 2, 'S2' (CLICK), failed: It broke.",
    )


def test_a_workflow_without_steps_fails():
    assert ended_run().outcome(GRACE) == (
        "failed",
        "No step was carried out: The workflow has no steps.",
    )


def test_a_run_that_did_not_succeed_is_never_completed():
    assert ended_run(False, succeeded=False).outcome(GRACE) == (
        "failed",
        "The run did not succeed and gave no reason.",
    )


def test_a_reason_is_never_longer_than_its_limit():
    run = Run("n", "wf")
    run.note_failure(StepFailure(run.end_step(), "N" * 500, "SHELL", "x" * 5000))
    run.end_step()
    run.work_done(succeeded=False)
    reason = run.outcome(GRACE).reason
    assert len(reason) == MAX_TEXT
    assert reason.endswith("… The run went on to its last step.")


def test_a_duration_is_said_in_words():
    said = [duration(s) for s in (600, 60, 90, 1, 0.5, 600.0)]
    assert said == [
        "10 minutes",
        "1 minute",
        "90 seconds",
        "1 second",
        "0.5 seconds",
        "10 minutes",
    ]


# -- what a text may hold --------------------------------------------------------


@pytest.mark.parametrize(
    "quoted",
    ["s3cret pä$$", "s3cret p?$$", repr("s3cret pä$$"), "line one", "line two"],
)
def test_a_setting_is_not_quoted_in_whatever_form(quoted):
    config = {"text": "s3cret pä$$", "lines": [{"body": "line one\nline two"}]}
    text = plain(f"cannot handle {quoted} here", config)
    assert text.replace("'", "") == "cannot handle … here."


@pytest.mark.parametrize(
    ("config", "said", "text"),
    [
        (
            {"command": "login --user bob --password hunter2"},
            "login: unexpected argument 'hunter2' after --password",
            "login: unexpected argument '…' after --password.",
        ),
        ({"command": "TOKEN=abc123 deploy"}, "bad token abc123", "bad token …"),
        ({"script": "cd shop\nsend 'pin 4711'"}, "send: 4711 refused", "send: … refused."),
        ({"code": 'key = "s3cret"\nsend(key)'}, "send: s3cret refused", "send: … refused."),
        ({"code": "send(4711)"}, "4711 refused", "… refused."),
        ({"command": "mysql -phunter2 shop"}, "password hunter2", "password …"),
        (
            {"command": "curl https://bob:hunter2@shop.example/x"},
            "bad password hunter2",
            "bad password …",
        ),
        ({"command": "login --password P@55w0rd"}, "bad password P@55w0rd", "bad password …"),
        ({"command": "login --password x9@k2"}, "bad password x9@k2", "bad password …"),
        ({"command": "login --password 'ab;cd'"}, "bad password ab;cd", "bad password …"),
        ({"text": 482913}, "cannot type 482913", "cannot type …"),
        ({"environment": {"PIN": "4711"}}, "PIN 4711 refused", "PIN … refused."),
    ],
)
def test_a_part_of_a_command_and_a_number_are_not_quoted(config, said, text):
    assert plain(said, config) == text


def test_names_stay_readable():
    config = {"workflowId": "login", "stateNames": ["Cart"], "note": "in"}
    assert plain("no path in login to Cart", config) == "no path in login to Cart."


def test_an_invalid_setting_is_named_without_its_value():
    error = (
        "2 validation errors for Config\n"
        "url\n"
        "  Field required [type=missing, input_value={'key': 'abc'}, input_type=dict]\n"
        "login.0.password\n"
        "  Input should be a valid string [type=string_type, input_value=12345, input_type=int]"
    )
    assert plain(error) == ("These settings are missing or not valid: 'url', 'login.0.password'.")


def test_the_first_error_that_says_something_counts():
    step_ = Step("Save", "CLICK")
    step_.note_error("All retry attempts exhausted")
    step_.note_error(None)
    assert step_.failure_text() == NO_REASON
    step_.note_look("Logo", found=False)
    assert step_.failure_text() == "The image 'Logo' was not found on the screen."
    step_.note_error("window is gone")
    step_.note_error("something later")
    assert step_.failure_text() == "window is gone."


# -- the real start, stop and pause ----------------------------------------------


@pytest.mark.parametrize("ending", ["stop", "limit"])
def test_a_paused_run_ends(bridge, ending):
    bridge.load(configuration(step("a", "Open"), step("b", "Save")))
    first = bridge.blocker("a")
    bridge.start(max_duration_seconds=2 if ending == "limit" else None)
    first.wait_entered()
    bridge.command("pause")
    first.release.set()
    bridge.wire.wait_for(lambda m: label(m) == "action_completed", "the end of the first step")
    assert bridge.executor._is_paused is True

    if ending == "stop":
        bridge.command("stop")

    end = bridge.only_end()
    assert verdict(end) == ("cancelled" if ending == "stop" else "timeout", False)
    assert bridge.library.done == ["a"]
    assert bridge.executor._is_paused is False


def test_a_paused_run_goes_on_when_it_is_resumed(bridge):
    bridge.load(configuration(step("a", "Open"), step("b", "Save")))
    first = bridge.blocker("a")
    bridge.start()
    first.wait_entered()
    bridge.command("pause")
    first.release.set()
    bridge.wire.wait_for(lambda m: label(m) == "action_completed", "the end of the first step")
    bridge.command("resume")
    assert verdict(bridge.only_end()) == ("completed", True)
    assert bridge.library.done == ["a", "b"]


def test_a_stop_inside_a_called_workflow_ends_every_level(bridge):
    bridge.load(
        configuration(
            step("in", "Log in", "RUN_WORKFLOW", workflowId="login"),
            step("c", "Close"),
            workflows=[
                {"id": "login", "name": "Login", "actions": [step("x", "Name"), step("y", "Send")]}
            ],
        )
    )
    inner = bridge.blocker("x")
    bridge.start()
    inner.wait_entered()
    bridge.command("stop")
    inner.release.set()

    assert bridge.only_end()["reason"] == "Stopped by the user after step 2."
    assert bridge.library.done == ["x"]
    ended = [m["node"]["id"] for m in bridge.wire.messages if label(m) == "workflow_failed"]
    assert ended == ["login", "wf"]


def test_a_stop_without_a_run_announces_nothing(bridge):
    bridge.load(configuration(step("a")))
    bridge.command("stop")
    assert bridge.ends() == []
    bridge.start()
    assert verdict(bridge.only_end()) == ("completed", True)


@pytest.mark.parametrize("limit", [0, -1, True, "60", float("nan"), float("inf")])
def test_a_limit_that_is_no_time_is_refused(bridge, limit):
    bridge.load(configuration(step("a")))
    answer = bridge.start(max_duration_seconds=limit)
    assert answer == {
        "success": False,
        "error": "max_duration_seconds must be a positive number of seconds, at most "
        f"{int(threading.TIMEOUT_MAX)}.",
    }
    assert bridge.start()["success"] is True
    bridge.only_end()


def test_a_run_whose_thread_cannot_start_still_ends(bridge, monkeypatch):
    bridge.load(configuration(step("a")))

    def no_thread(_thread: threading.Thread) -> None:
        raise RuntimeError("can't start new thread")

    with monkeypatch.context() as patched:
        patched.setattr(threading.Thread, "start", no_thread)
        bridge.start()
    end = bridge.only_end()
    assert verdict(end) == ("failed", False)
    assert end["reason"] == "can't start new thread."
    assert bridge.command("status")["is_running"] is False


def test_an_action_by_itself_is_not_part_of_the_run_that_is_on(bridge):
    bridge.load(configuration(step("a", "Open")))
    first = bridge.blocker("a")
    bridge.start()
    first.wait_entered()
    answers: list[dict] = []
    asking = threading.Thread(
        target=lambda: answers.append(bridge.command("execute_action", image_id="img"))
    )
    # Its lock keeps the run from ending before the action has been carried out.
    with bridge.executor._run_lock:
        asking.start()
        first.release.set()
        asking.join(PATIENCE_SECONDS)
    assert verdict(bridge.only_end()) == ("completed", True)
    assert [a["success"] for a in answers] == [True]
    alone = [s for s in bridge.steps() if s["node"]["id"] != "a"]
    assert [("run_number" in s, "step_number" in s) for s in alone] == [(False, False)]


def test_a_loop_does_not_quote_the_settings_of_the_steps_inside_it(bridge):
    bridge.load(
        configuration(
            step("again", "Again", "LOOP", actions=["enter"]),
            workflows=[
                {
                    "id": "parts",
                    "name": "Parts",
                    "actions": [step("enter", "Enter", "TYPE", text="hunter3")],
                }
            ],
        )
    )

    def fails() -> bool:
        raise RuntimeError("cannot type 'hunter3'")

    bridge.library.steps["again"] = fails
    bridge.start()

    assert bridge.only_end()["reason"] == "Step 1, 'Again' (LOOP), failed: cannot type '…'."


def test_a_workflow_that_cannot_be_read_does_not_hide_why_a_step_failed(bridge):
    bridge.load(configuration(step("a", "Open")))
    bridge.executor.gui_automation.workflows["odd"] = {"actions": 5}
    bridge.library.steps["a"] = lambda: False
    bridge.start()

    assert "gave no reason" in bridge.only_end()["reason"]
    assert [s["node"]["status"] for s in bridge.steps()] == ["failed"]


def test_a_stop_after_the_last_step_does_not_change_the_end(bridge):
    bridge.load(configuration(step("a", "Open")))
    # Longer than the test waits: a pause after the last step would hold the end back.
    bridge.executor.gui_automation.pause_between_steps_seconds = PATIENCE_SECONDS * 2
    bridge.start()
    bridge.wire.wait_for(lambda m: label(m) == "workflow_completed", "the end of the workflow")
    assert verdict(bridge.only_end()) == ("completed", True)


def test_an_event_with_an_object_in_it_does_not_fail_the_step(bridge):
    class Model:
        def model_dump(self, **_how: object) -> dict:
            return {"port": 1}

    bridge.load(configuration(step("a", "Open")))

    def tells() -> bool:
        bridge.library.context.emit_event("told", {"model": Model(), "other": object()})
        return True

    bridge.library.steps["a"] = tells
    bridge.start()

    assert verdict(bridge.only_end()) == ("completed", True)
    told = next(m for m in bridge.wire.messages if label(m) == "told")["data"]
    assert (told["model"], told["other"]) == ({"port": 1}, "<object>")


def test_a_navigation_without_a_configuration_does_not_block_the_next_run(bridge):
    answer = bridge.command("navigate_to_state", target_state_id="Cart")
    assert (answer["success"], answer["error"]) == (False, "No configuration is loaded.")
    assert bridge.command("status")["is_running"] is False

    bridge.load(configuration(step("a")))
    assert bridge.start()["success"] is True
    assert verdict(bridge.only_end()) == ("completed", True)
