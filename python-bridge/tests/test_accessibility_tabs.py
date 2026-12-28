"""An accessibility action reads and acts in the browser and tab that its target names.

The browsers in most tests are fakes, whose tab is chosen by the library's own rule. The
tests at the end use a private headless Chromium, and are skipped where there is none.
"""

import asyncio
import json
import re
import shutil
import subprocess
import threading
import time
import urllib.request
from collections.abc import Callable, Iterator
from concurrent.futures import Future
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest
from accessibility_bridge import Bridge, Browsers, FakeCapture, action_on, in_bridge

import executor_commands.accessibility as commands_module
import services.accessibility_capture_service as service_module
from executor_commands.accessibility import AccessibilityCommands
from services.accessibility_capture_service import AccessibilityCaptureService

SHOP, BANK = "http://shop.test/", "http://bank.test/"


@pytest.fixture
def browsers(monkeypatch: pytest.MonkeyPatch) -> Browsers:
    browsers = Browsers()
    monkeypatch.setattr(
        service_module, "CDPAccessibilityCapture", lambda _config: FakeCapture(browsers)
    )
    return browsers


@pytest.mark.parametrize("capture_first", [True, False])
@pytest.mark.parametrize("ref", [None, "@e1"])
def test_an_action_on_another_port_or_tab_acts_in_that_one(
    browsers: Browsers, capture_first: bool, ref: str | None
) -> None:
    browsers.tabs = {1: {"S": SHOP, "B": BANK}, 2: {"T": SHOP}}
    more = {"captureFirst": capture_first} | ({"ref": ref} if ref else {})

    async def click_in_each(bridge: Bridge) -> None:
        for target in (
            {"cdpPort": 1, "cdpPageUrl": "shop"},
            {"cdpPort": 2, **more},
            {"cdpPort": 1, "cdpPageUrl": "bank", **more},
            {"cdpPort": 1, "cdpPageUrl": "shop", **more},
        ):
            assert await bridge.gui.execute_action(action_on("CLICK", **target))

    in_bridge(click_in_each)
    assert [act[1:3] for act in browsers.acts] == [(1, "S"), (2, "T"), (1, "B"), (1, "S")]


def test_actions_on_one_tab_share_the_connection_and_the_tree(browsers: Browsers) -> None:
    browsers.tabs = {1: {"S": SHOP}}

    async def work(bridge: Bridge) -> None:
        for capture_first in (True, False, True):
            assert not await bridge.run("CLICK", cdpPort=1, captureFirst=capture_first)
        captured = [log for log in bridge.logs if log.startswith("Capturing")]
        assert len(captured) == 2 and len(browsers.captures) == 1

    in_bridge(work)


@pytest.mark.parametrize("page, says", [(None, "Several"), ("test", "2 open"), ("x", "No open")])
def test_an_unclear_tab_fails_the_action_and_lists_the_tabs(
    browsers: Browsers, page: str | None, says: str
) -> None:
    browsers.tabs = {1: {"S": SHOP, "B": BANK}}
    more = {"cdpPageUrl": page} if page else {}

    async def work(bridge: Bridge) -> None:
        error = await bridge.run("CLICK", cdpPort=1, **more)
        assert says in error and SHOP in error and BANK in error

    bridge = in_bridge(work)
    assert browsers.acts == [] and bridge.library == []


def test_an_action_never_takes_the_first_tab_that_was_looked_at(browsers: Browsers) -> None:
    browsers.tabs = {1: {"S": SHOP, "B": BANK}}

    async def work(bridge: Bridge) -> None:
        service = bridge.gui._get_accessibility_service()
        assert (await service.capture_accessibility_tree(cdp_port=1))["success"]
        assert "Several" in await bridge.run("CLICK", cdpPort=1, captureFirst=False)
        assert "No open" in await bridge.run("CLICK", cdpPort=1, cdpPageUrl="auto")

    in_bridge(work)


def test_a_failed_reconnect_reads_as_disconnected(browsers: Browsers) -> None:
    browsers.tabs = {1: {"S": SHOP}}

    async def work(bridge: Bridge) -> None:
        service = bridge.gui._get_accessibility_service()
        assert not await bridge.run("CLICK", cdpPort=1)
        assert "Failed to connect to CDP at localhost:2" in await bridge.run("CLICK", cdpPort=2)
        assert not service.is_connected
        assert not (await service.click_ref("@e1"))["success"]
        assert not service.get_current_snapshot()["success"]

    in_bridge(work)
    assert len(browsers.acts) == 1


def test_a_lost_connection_comes_back_to_its_tab(browsers: Browsers) -> None:
    browsers.tabs = {1: {"S": SHOP}}

    async def work(bridge: Bridge) -> None:
        assert not await bridge.run("CLICK", cdpPort=1)
        browsers.tabs[1] = {"B": BANK, "S": SHOP}
        browsers.captures[-1].at = None
        assert not bridge.gui._get_accessibility_service().is_connected
        assert not await bridge.run("CLICK", cdpPort=1, captureFirst=False)

    in_bridge(work)
    assert [act[2] for act in browsers.acts] == ["S", "S"]
    assert len(browsers.captures) == 2


def test_a_closed_tab_fails_one_action_unless_an_address_names_the_next(
    browsers: Browsers,
) -> None:
    browsers.tabs = {1: {"S": SHOP}}

    async def work(bridge: Bridge) -> None:
        assert not await bridge.run("CLICK", cdpPort=1)
        browsers.tabs[1] = {"S2": SHOP}
        error = await bridge.run("CLICK", cdpPort=1)
        assert "The browser tab that was used is closed" in error and SHOP in error
        assert not await bridge.run("CLICK", cdpPort=1)
        assert not await bridge.run("CLICK", cdpPort=1, cdpPageUrl="shop")
        browsers.tabs[1] = {"S3": SHOP}
        assert not await bridge.run("CLICK", cdpPort=1, cdpPageUrl="shop")

    in_bridge(work)
    assert [act[2] for act in browsers.acts] == ["S", "S2", "S2", "S3"]


@pytest.mark.parametrize("ref", [None, "@e2"])
@pytest.mark.parametrize(
    "clears", [{}, {"clearFirst": True}, {"clearBefore": True}, {"clear_before": True}]
)
def test_type_types_into_the_element_and_logs_no_text(
    browsers: Browsers, caplog: pytest.LogCaptureFixture, ref: str | None, clears: dict[str, bool]
) -> None:
    browsers.tabs = {1: {"S": SHOP}}
    named = {"ref": ref} if ref else {"name": "Email"}

    async def work(bridge: Bridge) -> None:
        with caplog.at_level("DEBUG"):
            assert not await bridge.run("TYPE", {"text": "s3cret", **clears}, cdpPort=1, **named)
            browsers.act_succeeds = False
            assert await bridge.run("TYPE", {"text": "s3cret", **clears}, cdpPort=1, **named)
        assert "s3cret" not in caplog.text + str(bridge.logs) + str(bridge.errors)

    in_bridge(work)
    assert browsers.acts == [("type", 1, "S", "@e2", "s3cret", bool(clears))] * 2


def test_the_events_and_the_record_of_type_mask_the_text(browsers: Browsers) -> None:
    browsers.tabs = {1: {"S": SHOP}}

    async def work(bridge: Bridge) -> None:
        assert not await bridge.run("TYPE", {"text": "s3cret"}, cdpPort=1)
        browsers.act_succeeds = False
        assert await bridge.run("TYPE", {"text": "s3cret"}, cdpPort=1)
        assert len(bridge.events) == 4
        for event in bridge.events:
            assert "s3cret" not in event and "'text': '***'" in event
        assert "execution_record" in bridge.events[1]
        assert "s3cret" not in str(bridge.timeline)

    in_bridge(work)
    assert [act[4] for act in browsers.acts] == ["s3cret"] * 2


@pytest.mark.parametrize("option", ["pressEnter", "press_enter"])
@pytest.mark.parametrize("presses", [True, False])
def test_type_presses_enter_when_asked(browsers: Browsers, presses: bool, option: str) -> None:
    browsers.tabs = {1: {"S": SHOP}}

    async def work(bridge: Bridge) -> None:
        config = {"text": "ann", option: presses}
        assert not await bridge.run("TYPE", config, cdpPort=1, name="Email")

    in_bridge(work)
    assert [act[0] for act in browsers.acts] == ["type", "enter"][: 1 + presses]


def test_enter_that_is_not_pressed_fails_the_action(
    browsers: Browsers, monkeypatch: pytest.MonkeyPatch
) -> None:
    browsers.tabs = {1: {"S": SHOP}}

    async def not_pressed(_self: FakeCapture) -> bool:
        return False

    monkeypatch.setattr(FakeCapture, "press_enter", not_pressed)

    async def work(bridge: Bridge) -> None:
        config = {"text": "ann", "pressEnter": True}
        assert "Enter was not pressed" in await bridge.run("TYPE", config, cdpPort=1)

    in_bridge(work)


@pytest.mark.parametrize(
    "kind, option, value",
    [
        ("CLICK", "mouseButton", "RIGHT"),
        ("CLICK", "numberOfClicks", 2),
        ("CLICK", "pressDuration", 100),
        ("CLICK", "pauseAfterPress", 100),
        ("CLICK", "pauseAfterRelease", 100),
        ("CLICK", "verify", {"mode": "IMAGE_APPEARS"}),
        ("CLICK", "mouse_button", "RIGHT"),
        ("CLICK", "number_of_clicks", 2),
        ("TYPE", "click_target", {"type": "currentPosition"}),
        ("TYPE", "modifiers", ["ctrl"]),
        ("TYPE", "clickTarget", {"type": "coordinates"}),
    ],
)
def test_an_option_that_a_page_element_does_not_support_fails(
    browsers: Browsers, kind: str, option: str, value: Any
) -> None:
    browsers.tabs = {1: {"S": SHOP}}

    async def work(bridge: Bridge) -> None:
        error = await bridge.run(kind, {"text": "ann", option: value}, cdpPort=1)
        camel = re.sub("_(.)", lambda found: found[1].upper(), option)
        assert f"{kind} on an element of a page does not support {camel}" in error

    in_bridge(work)
    assert browsers.acts == []


@pytest.mark.parametrize(
    "kind, config",
    [
        ("CLICK", {"mouseButton": "LEFT", "numberOfClicks": 1, "pressDuration": 0, "verify": None}),
        ("CLICK", {"mouse_button": "left", "number_of_clicks": 1, "hold_duration": 0}),
        ("CLICK", {"verify": {"mode": "NONE"}}),
        ("CLICK", {"verify": {"mode": "none", "timeout": 5}}),
        # What the web app starts a TYPE with. The model as a whole refuses its textSource
        (
            "TYPE",
            {
                "text": "ann",
                "textSource": "stateString",
                "selectedState": None,
                "selectedStateStrings": [],
                "typing_delay": 50,
                "clear_before": False,
                "press_enter": False,
                "modifiers": [],
            },
        ),
    ],
)
def test_options_that_ask_for_nothing_more_are_taken(
    browsers: Browsers, kind: str, config: dict[str, Any]
) -> None:
    browsers.tabs = {1: {"S": SHOP}}

    async def work(bridge: Bridge) -> None:
        assert not await bridge.run(kind, config, cdpPort=1)

    in_bridge(work)
    assert len(browsers.acts) == 1


def test_a_selector_means_the_control_and_not_the_page_of_that_name(browsers: Browsers) -> None:
    browsers.tabs = {1: {"S": SHOP}}

    async def work(bridge: Bridge) -> None:
        assert not await bridge.run("CLICK", cdpPort=1, name="Pay")

    in_bridge(work)
    assert browsers.acts == [("click", 1, "S", "@e1")]


def test_the_page_is_no_match_without_a_role(browsers: Browsers) -> None:
    browsers.tabs = {1: {"S": SHOP}}
    browsers.page_name = "Shop"

    async def work(bridge: Bridge) -> None:
        assert "No elements found" in await bridge.run("CLICK", cdpPort=1, name="Shop")

    in_bridge(work)
    assert browsers.acts == []


def test_with_a_role_the_first_match_of_the_page_is_taken(browsers: Browsers) -> None:
    browsers.tabs = {1: {"S": SHOP}}

    async def work(bridge: Bridge) -> None:
        assert not await bridge.run("CLICK", cdpPort=1, name="Pay", role=["button", "document"])

    in_bridge(work)
    assert browsers.acts == [("click", 1, "S", "@e0")]


@pytest.mark.parametrize(
    "target, says",
    [
        ({"name": None}, "needs a ref, role, name, nameContains or isInteractive"),
        ({"name": ""}, "must not be empty"),
        ({"cdpPort": "s3cret"}, "cdpPort: Input should be a valid integer"),
    ],
)
def test_a_target_that_names_nothing_is_refused(
    browsers: Browsers, caplog: pytest.LogCaptureFixture, target: dict[str, Any], says: str
) -> None:
    browsers.tabs = {1: {"S": SHOP}}
    page = {"cdpPort": 1, "cdpPageUrl": SHOP + "?token=s3cret"}

    async def work(bridge: Bridge) -> None:
        with caplog.at_level("DEBUG"):
            error = await bridge.run("CLICK", **(page | target))
        assert "The accessibility target is not valid" in error and says in error
        assert "s3cret" not in error + caplog.text + str(bridge.logs)

    in_bridge(work)
    assert browsers.acts == []


def test_a_target_is_read_in_both_spellings(browsers: Browsers) -> None:
    browsers.tabs = {1: {"S": SHOP, "B": BANK}}
    snake = {"name": None, "name_contains": "Ema", "cdp_port": 1, "cdp_page_url": "bank"}

    async def work(bridge: Bridge) -> None:
        # Neither null nor a field that is not used here makes a target invalid
        assert not await bridge.run("FOCUS", **snake, cdpHost=None, searchOptions="x")

    in_bridge(work)
    assert browsers.acts == [("focus", 1, "B", "@e2")]


def test_overlapping_actions_each_stay_in_their_tab(browsers: Browsers) -> None:
    browsers.tabs = {1: {"S": SHOP, "B": BANK}}

    async def work(bridge: Bridge) -> None:
        browsers.hold = {"S": asyncio.Event()}
        both = [
            asyncio.create_task(
                bridge.gui.execute_action(action_on("CLICK", cdpPort=1, cdpPageUrl=page))
            )
            for page in ("shop", "bank")
        ]
        await asyncio.sleep(0.01)
        browsers.hold["S"].set()
        assert await asyncio.gather(*both) == [True, True]

    in_bridge(work)
    assert browsers.acts == [("click", 1, "S", "@e1"), ("click", 1, "B", "@e1")]


def test_a_stopped_run_does_nothing_more_in_the_page_of_the_next(
    browsers: Browsers, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr("gui_automation.time.sleep", lambda _s: None)
    browsers.tabs = {1: {"S": SHOP, "B": BANK}}
    in_shop = action_on("CLICK", cdpPort=1, cdpPageUrl="shop")
    in_bank = action_on("CLICK", cdpPort=1, cdpPageUrl="bank")
    nested = {"id": "n", "type": "RUN_WORKFLOW", "config": {"workflowId": "inner"}}

    async def work(bridge: Bridge) -> None:
        gui = bridge.gui
        gui.workflows.update(
            old={"actions": [in_shop, in_shop, nested]},
            inner={"actions": [in_shop]},
            new={"actions": [in_bank, in_bank]},
        )
        browsers.hold = {"S": asyncio.Event()}
        gui.set_running(True)
        old = asyncio.create_task(gui.execute_workflow("old"))
        await asyncio.sleep(0.01)
        # Stopped while its first action reads the page, and started again
        gui.set_running(False)
        gui.set_running(True)
        new = asyncio.create_task(gui.execute_workflow("new"))
        await asyncio.sleep(0.01)
        browsers.hold["S"].set()
        assert not await old
        assert await new
        assert "The run of this action was stopped" in bridge.errors

    in_bridge(work)
    assert browsers.acts == [("click", 1, "B", "@e1")] * 2
    # One for each run: the old one did not take the browser from the new one either
    assert len(browsers.captures) == 2


def test_a_match_without_a_ref_is_not_acted_on(browsers: Browsers) -> None:
    browsers.tabs = {1: {"S": SHOP}}

    async def work(bridge: Bridge) -> None:
        assert "No elements found" in await bridge.run("CLICK", cdpPort=1, name="Only read")
        # Its label comes first and has none
        assert not await bridge.run("FOCUS", cdpPort=1, name="Email")

    in_bridge(work)
    assert browsers.acts == [("focus", 1, "S", "@e2")]


def test_a_failed_capture_leaves_no_old_tree_to_act_on(browsers: Browsers) -> None:
    browsers.tabs = {1: {"S": SHOP}}

    async def work(bridge: Bridge) -> None:
        assert not await bridge.run("CLICK", cdpPort=1)
        browsers.capture_succeeds = False
        assert "could not be read" in await bridge.run("CLICK", cdpPort=1)
        assert "could not be read" in await bridge.run("CLICK", cdpPort=1, captureFirst=False)

    in_bridge(work)
    assert len(browsers.acts) == 1


def test_the_query_of_an_address_is_told_to_nobody(
    browsers: Browsers, caplog: pytest.LogCaptureFixture
) -> None:
    browsers.tabs = {1: {"S": SHOP + "?token=s3cret", "B": BANK + "?token=s3cret"}}

    async def work(bridge: Bridge) -> None:
        with caplog.at_level("DEBUG"):
            for page in (None, "test", "x"):
                error = await bridge.run("CLICK", cdpPort=1, cdpPageUrl=page)
                assert SHOP in error and BANK in error
            assert not await bridge.run("CLICK", cdpPort=1, cdpPageUrl="shop")
            browsers.tabs[1] = {"B": BANK + "?token=s3cret"}
            assert BANK in await bridge.run("CLICK", cdpPort=1, cdpPageUrl="shop")
        assert "s3cret" not in caplog.text + str(bridge.logs + bridge.events + bridge.timeline)

    in_bridge(work)


def test_a_new_run_chooses_its_tabs_anew(browsers: Browsers) -> None:
    async def work(bridge: Bridge) -> None:
        gui = bridge.gui
        browsers.tabs = {1: {"S": SHOP}, 2: {"T": SHOP}}
        gui.set_running(True)
        assert not await bridge.run("CLICK", cdpPort=1, cdpPageUrl="shop")
        assert not await bridge.run("CLICK", cdpPort=2)
        # The shop's tab went on to the bank, and the other browser started again
        browsers.tabs = {1: {"S": BANK, "S2": SHOP}, 2: {"T2": SHOP}}
        gui.set_running(True)
        assert not await bridge.run("CLICK", cdpPort=1, cdpPageUrl="shop")
        gui.set_running(False)
        gui.set_running(True)
        assert not await bridge.run("CLICK", cdpPort=1, cdpPageUrl="shop", captureFirst=False)
        assert not await bridge.run("CLICK", cdpPort=2)

    in_bridge(work)
    assert [act[2] for act in browsers.acts] == ["S", "T", "S", "S2", "T2"]


def test_every_action_gets_a_timeline_entry_without_what_the_page_holds(
    browsers: Browsers,
) -> None:
    browsers.tabs = {1: {"S": SHOP}}

    async def work(bridge: Bridge) -> None:
        assert not await bridge.run("CLICK", cdpPort=1)
        assert not await bridge.run("FOCUS", cdpPort=1)
        told = [entry["textContent"] for entry in bridge.timeline]
        assert told == ["Action: CLICK (success=True)", "Action: FOCUS (success=True)"]

    in_bridge(work)


@pytest.mark.parametrize("field", ["clickTarget", "click_target"])
def test_the_text_is_masked_when_the_library_types_into_an_element(
    browsers: Browsers, field: str
) -> None:
    element = {"type": "accessibility", "name": "Email"}
    action = {"id": "a", "type": "TYPE", "config": {"text": "s3cret", field: element}}

    async def work(bridge: Bridge) -> None:
        assert await bridge.gui.execute_action(action)
        assert len(bridge.events) == 2 and "s3cret" not in str(bridge.events)
        assert bridge.library == ["execute_action"]

    in_bridge(work)


def test_type_without_a_text_fails(browsers: Browsers) -> None:
    browsers.tabs = {1: {"S": SHOP}}

    async def work(bridge: Bridge) -> None:
        assert "no text" in await bridge.run("TYPE", cdpPort=1)

    in_bridge(work)
    assert browsers.acts == []


def test_a_click_that_fails_never_uses_the_real_mouse(browsers: Browsers) -> None:
    browsers.tabs = {1: {"S": SHOP}}
    browsers.act_succeeds = False

    async def work(bridge: Bridge) -> None:
        assert "CLICK on @e1 failed" in await bridge.run("CLICK", cdpPort=1)

    assert in_bridge(work).library == []


@pytest.fixture
def commands() -> Iterator[Any]:
    loop = asyncio.new_event_loop()
    thread = threading.Thread(target=loop.run_forever, daemon=True)
    thread.start()
    commands: Any = AccessibilityCommands()
    commands._accessibility_capture_service = AccessibilityCaptureService()
    commands._get_or_create_async_loop = lambda: loop
    commands.event_manager = SimpleNamespace(emit_log=lambda *_: None)
    yield commands
    loop.call_soon_threadsafe(loop.stop)
    thread.join(10)
    loop.close()


@pytest.mark.parametrize("target", [{}, {"target": "auto"}, {"target": None}])
def test_the_capture_command_reads_the_tab_that_is_first_now(
    browsers: Browsers, commands: Any, target: dict[str, Any]
) -> None:
    browsers.tabs = {1: {"S": SHOP, "B": BANK}}
    capture = commands._handle_capture_accessibility
    first = capture({"cdp_port": 1, **target})
    assert first["success"] and first["stats"]["url"] == SHOP
    browsers.tabs[1] = {"B": BANK, "S": SHOP}
    assert capture({"cdp_port": 1, **target})["stats"]["url"] == BANK
    # No connection is left open to the tab that was first
    assert [c.at for c in browsers.captures] == [None, (1, "B")]


@pytest.mark.parametrize("target", [1, "1", "bank"])
def test_the_capture_command_takes_an_index_or_an_address(
    browsers: Browsers, commands: Any, target: str | int
) -> None:
    browsers.tabs = {1: {"S": SHOP, "B": BANK}}
    result = commands._handle_capture_accessibility({"cdp_port": 1, "target": target})
    assert result["stats"]["url"] == BANK


def test_a_command_that_passes_its_time_limit_is_ended(
    browsers: Browsers, commands: Any, monkeypatch: pytest.MonkeyPatch
) -> None:
    browsers.tabs = {1: {"S": SHOP, "B": BANK}}
    browsers.hold = {"S": asyncio.Event()}
    wait = commands_module._result_of
    monkeypatch.setattr(
        commands_module, "_result_of", lambda future, _limit, *does: wait(future, 0.3, *does)
    )
    capture = commands._handle_capture_accessibility
    slow = capture({"cdp_port": 1, "target": "shop"})
    assert not slow["success"] and "took longer than 0.3 seconds" in slow["error"]
    # It would hold up the next one if it still ran
    assert capture({"cdp_port": 1, "target": "bank"})["stats"]["url"] == BANK
    assert commands._handle_click_ref({"ref": "@e1"})["success"]
    assert browsers.acts == [("click", 1, "B", "@e1")]
    assert [c.at for c in browsers.captures] == [None, (1, "B")]


@pytest.mark.parametrize("does", ["click", "typing"])
def test_the_time_limit_tells_what_may_have_happened(
    browsers: Browsers, commands: Any, monkeypatch: pytest.MonkeyPatch, does: str
) -> None:
    browsers.tabs = {1: {"S": SHOP}}
    wait = commands_module._result_of
    assert commands._handle_capture_accessibility({"cdp_port": 1})["success"]
    monkeypatch.setattr(
        commands_module, "_result_of", lambda future, _limit, *does: wait(future, 0.2, *does)
    )

    async def slowly(*_args: Any, **_options: Any) -> bool:
        await asyncio.sleep(60)
        return True

    monkeypatch.setattr(FakeCapture, "click_by_ref", slowly)
    monkeypatch.setattr(FakeCapture, "type_by_ref", slowly)
    act = commands._handle_click_ref if does == "click" else commands._handle_fill_ref
    error = act({"ref": "@e1", "value": "ann"})["error"]
    assert f"was ended. The {does} may already have happened" in error


def test_a_result_at_the_time_limit_is_kept() -> None:
    class DoneJustNow(Future[dict[str, Any]]):
        def result(self, timeout: float | None = None) -> dict[str, Any]:
            if timeout is not None:
                self.set_result({"success": True})
                raise TimeoutError
            return super().result()

    assert commands_module._result_of(DoneJustNow(), 1) == {"success": True}


def test_overlapping_captures_and_actions_take_turns(browsers: Browsers) -> None:
    browsers.tabs = {1: {"S": SHOP, "B": BANK}}

    async def steps() -> None:
        browsers.hold = {"S": asyncio.Event()}
        service = AccessibilityCaptureService()
        shop = asyncio.create_task(service.capture_accessibility_tree("shop", cdp_port=1))
        await asyncio.sleep(0.01)
        click = asyncio.create_task(service.click_ref("@e1"))
        bank = asyncio.create_task(service.capture_accessibility_tree("bank", cdp_port=1))
        await asyncio.sleep(0.01)
        assert browsers.acts == [] and len(browsers.captures) == 1
        browsers.hold["S"].set()
        assert (await shop)["stats"]["url"] == SHOP
        assert (await click)["success"]
        assert (await bank)["stats"]["url"] == BANK
        assert service.get_current_snapshot()["stats"]["url"] == BANK
        assert service.has_snapshot_of("bank", "localhost", 1)
        await service.disconnect()

    asyncio.run(steps())
    assert browsers.acts == [("click", 1, "S", "@e1")]
    assert [c.at for c in browsers.captures] == [None, None]


def test_a_cancelled_connect_leaves_no_connection(
    browsers: Browsers, monkeypatch: pytest.MonkeyPatch
) -> None:
    browsers.tabs = {1: {"S": SHOP}}
    connect = FakeCapture.connect

    async def connect_slowly(self: FakeCapture, *args: Any, **kwargs: Any) -> bool:
        await connect(self, *args, **kwargs)
        await asyncio.sleep(60)
        return True

    monkeypatch.setattr(FakeCapture, "connect", connect_slowly)

    async def steps() -> None:
        service = AccessibilityCaptureService()
        with pytest.raises(TimeoutError):
            await asyncio.wait_for(service.capture_accessibility_tree("shop", cdp_port=1), 0.05)
        assert not service.is_connected

    asyncio.run(steps())
    assert [c.at for c in browsers.captures] == [None]


def test_auto_connect_reads_the_first_of_several_tabs(
    browsers: Browsers, monkeypatch: pytest.MonkeyPatch
) -> None:
    browsers.tabs = {2: {"S": SHOP, "B": BANK}}
    service = AccessibilityCaptureService()

    async def scan(*_args: Any) -> dict[str, Any]:
        extension = {"title": "", "url": "chrome-extension://x/", "type": "page"}
        return {"success": True, "available_ports": [2], "targets": {2: [extension]}}

    monkeypatch.setattr(service, "scan_cdp_ports", scan)
    result = asyncio.run(service.auto_connect())
    assert result["success"] and result["port"] == 2
    assert result["target"] == {"title": SHOP, "url": SHOP, "type": "page"}


# With a real browser


def _chromium() -> str | None:
    from playwright.sync_api import sync_playwright

    with sync_playwright() as playwright:
        own = Path(playwright.chromium.executable_path)
    # Playwright's own, else that of another version of it, else an installed one
    browsers, place = own.parents[2], own.relative_to(own.parents[1])
    for program in (own, *sorted(browsers.glob(f"chromium-*/{place}"), reverse=True)):
        if program.exists():
            return str(program)
    names = ("chromium", "google-chrome", "chromium-browser")
    return next(filter(None, map(shutil.which, names)), None)


class RealBrowser:
    def __init__(self, port: int, web: str) -> None:
        self.port, self.web = port, web

    def ask(self, path: str, method: str = "GET") -> Any:
        request = urllib.request.Request(f"http://127.0.0.1:{self.port}/json{path}", method=method)
        with urllib.request.urlopen(request, timeout=30) as answer:
            body = answer.read()
        return json.loads(body) if body[:1] in b"[{" else body

    def title(self, page: str) -> str:
        """The title of the tab that shows this page, or an empty text."""
        shown = [t["title"] for t in self.ask("") if t["url"] == f"{self.web}/{page}"]
        return shown[0] if shown else ""

    def show(self, *pages: str) -> None:
        """Have these pages in tabs of their own, and no others open."""
        until(lambda: any(t["type"] == "page" for t in self.ask("")))
        before = [t["id"] for t in self.ask("") if t["type"] == "page"]
        for page in pages:
            self.ask(f"/new?{self.web}/{page}", "PUT")
            until(lambda page=page: self.title(page) == page)
        for tab in before:
            self.ask(f"/close/{tab}")
        until(lambda: sum(t["type"] == "page" for t in self.ask("")) == len(pages))


def until(is_so: Callable[[], bool]) -> None:
    end = time.monotonic() + 30
    while not is_so():
        assert time.monotonic() < end, "The browser did not get there"
        time.sleep(0.05)


@pytest.fixture
def start_browser(tmp_path: Path) -> Iterator[Callable[[], RealBrowser]]:
    """Each page tells by its title what was done in it."""
    program = _chromium()
    if program is None:
        pytest.skip("There is no Chromium on this computer")

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            name = self.path.strip("/")
            self.send_response(200)
            self.send_header("Content-Type", "text/html")
            self.end_headers()
            self.wfile.write(
                f"<!doctype html><title>{name}</title>"
                f"<button onclick=\"document.title='paid in {name}'\">Pay</button>"
                "<input aria-label=Email oninput='document.title=this.value'"
                ' onkeydown=\'if (event.key == "Enter") document.title += " sent"\'>'.encode()
            )

        def log_message(self, *_args: Any) -> None:
            pass

    web = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=web.serve_forever, daemon=True).start()
    processes = []

    def start() -> RealBrowser:
        profile = tmp_path / str(len(processes))
        process = subprocess.Popen(
            [
                program,
                "--headless",
                "--no-sandbox",
                "--no-first-run",
                "--remote-debugging-port=0",
                f"--user-data-dir={profile}",
            ],
            stderr=subprocess.DEVNULL,
        )
        processes.append(process)
        chosen = profile / "DevToolsActivePort"
        until(lambda: chosen.exists() and "\n" in chosen.read_text())
        port = int(chosen.read_text().splitlines()[0])
        return RealBrowser(port, f"http://127.0.0.1:{web.server_port}")

    try:
        yield start
    finally:
        for process in processes:
            process.terminate()
            process.wait(30)
        web.shutdown()
        web.server_close()


def test_real_browsers_and_tabs_are_told_apart(start_browser: Callable[[], RealBrowser]) -> None:
    first, second = start_browser(), start_browser()
    first.show("shop", "bank", "Pay")
    second.show("other")

    async def work(bridge: Bridge) -> None:
        assert not await bridge.run("CLICK", cdpPort=first.port, cdpPageUrl="/shop")
        # Another port, then another tab, each without asking for a new tree
        assert not await bridge.run("CLICK", cdpPort=second.port, captureFirst=False)
        named = {"name": "Email", "captureFirst": False}
        assert not await bridge.run(
            "TYPE",
            {"text": "ann", "pressEnter": True},
            cdpPort=first.port,
            cdpPageUrl="/bank",
            **named,
        )
        # The page has the name of its button
        assert not await bridge.run("CLICK", cdpPort=first.port, cdpPageUrl="/Pay")
        # Several tabs, and none named
        error = await bridge.run("CLICK", cdpPort=first.port)
        assert "Several browser tabs are open" in error
        assert f"{first.web}/shop" in error and f"{first.web}/bank" in error

    bridge = in_bridge(work)
    until(lambda: first.title("shop") == "paid in shop")
    until(lambda: first.title("Pay") == "paid in Pay")
    until(lambda: second.title("other") == "paid in other")
    until(lambda: first.title("bank") == "ann sent")
    assert bridge.library == []


def test_auto_connect_works_with_several_real_tabs(
    start_browser: Callable[[], RealBrowser],
) -> None:
    browser = start_browser()
    browser.show("shop", "bank")

    async def steps() -> dict[str, Any]:
        service = AccessibilityCaptureService()
        try:
            return await service.auto_connect("127.0.0.1", [browser.port])
        finally:
            await service.disconnect()

    first = next(tab for tab in browser.ask("") if tab["type"] == "page")
    result = asyncio.run(steps())
    assert result["success"], result
    assert result["target"]["title"] == first["title"]
