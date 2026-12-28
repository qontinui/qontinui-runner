"""An accessibility action reads and acts in the browser and tab that its target names.

The browsers in most tests are fakes, whose tab is chosen by the library's own rule. The
tests at the end use a private headless Chromium, and are skipped where there is none.
"""

import asyncio
import json
import shutil
import subprocess
import threading
import time
import urllib.request
from collections.abc import Callable, Iterator
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest
from accessibility_bridge import Bridge, Browsers, FakeCapture, action_on, in_bridge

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
@pytest.mark.parametrize("clears", [{}, {"clearFirst": True}, {"clearBefore": True}])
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


@pytest.mark.parametrize("target", [{}, {"target": "auto"}, {"target": None}])
def test_the_capture_command_reads_the_first_of_several_tabs(
    browsers: Browsers, target: dict[str, Any]
) -> None:
    browsers.tabs = {1: {"S": SHOP, "B": BANK}}
    loop = asyncio.new_event_loop()
    threading.Thread(target=loop.run_forever, daemon=True).start()
    commands: Any = AccessibilityCommands()
    commands._accessibility_capture_service = AccessibilityCaptureService()
    commands._get_or_create_async_loop = lambda: loop
    commands.event_manager = SimpleNamespace(emit_log=lambda *_: None)
    try:
        capture = commands._handle_capture_accessibility
        first = capture({"cdp_port": 1, **target})
        assert first["success"] and first["stats"]["url"] == SHOP
        assert capture({"cdp_port": 1, "target": "bank"})["stats"]["url"] == BANK
    finally:
        loop.call_soon_threadsafe(loop.stop)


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
                "<input aria-label=Email oninput='document.title=this.value'>".encode()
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
    first.show("shop", "bank")
    second.show("other")

    async def work(bridge: Bridge) -> None:
        assert not await bridge.run("CLICK", cdpPort=first.port, cdpPageUrl="/shop")
        # Another port, then another tab, each without asking for a new tree
        assert not await bridge.run("CLICK", cdpPort=second.port, captureFirst=False)
        named = {"name": "Email", "captureFirst": False}
        assert not await bridge.run(
            "TYPE", {"text": "ann"}, cdpPort=first.port, cdpPageUrl="/bank", **named
        )
        # Several tabs, and none named
        error = await bridge.run("CLICK", cdpPort=first.port)
        assert "Several browser tabs are open" in error
        assert f"{first.web}/shop" in error and f"{first.web}/bank" in error

    bridge = in_bridge(work)
    until(lambda: first.title("shop") == "paid in shop")
    until(lambda: second.title("other") == "paid in other")
    until(lambda: first.title("bank") == "ann")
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

    result = asyncio.run(steps())
    assert result["success"], result
    assert result["target"]["title"] in ("shop", "bank")
