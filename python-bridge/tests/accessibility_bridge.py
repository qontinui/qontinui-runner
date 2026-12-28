"""Fake browsers, and a GUIAutomation to act in them, for the tests of accessibility targets."""

import asyncio
from collections.abc import Awaitable, Callable
from types import SimpleNamespace
from typing import Any

from qontinui.hal.implementations.accessibility.cdp_pages import choose_tab
from qontinui_schemas.accessibility import (
    AccessibilityBackend,
    AccessibilityNode,
    AccessibilityRole,
    AccessibilitySnapshot,
)

from execution_tree import ExecutionTree
from gui_automation import GUIAutomation
from services.unified_data_collector import UnifiedDataCollector


class Browsers:
    """Fake browsers by port: the address of each tab by its id, the newest first."""

    def __init__(self) -> None:
        self.tabs: dict[int, dict[str, str]] = {}
        self.captures: list[FakeCapture] = []
        # (what, port, tab, ref, ...)
        self.acts: list[tuple[Any, ...]] = []
        self.act_succeeds = True
        self.capture_succeeds = True
        self.page_name = "Pay"
        # Wait for it before the tree of this tab is read
        self.hold: dict[str, asyncio.Event] = {}


class FakeCapture:
    """A connection to a fake browser, as CDPAccessibilityCapture is to a real one."""

    def __init__(self, browsers: Browsers) -> None:
        self.browsers = browsers
        self.tab_id: str | None = None
        self.may_replace_tab = False
        self.at: tuple[int, str] | None = None
        self.nodes: dict[str, AccessibilityNode] = {}
        browsers.captures.append(self)

    async def connect(
        self, target: str | int | None = None, *, host: str = "localhost", port: int = 9222
    ) -> bool:
        self.at = None
        if port not in self.browsers.tabs:
            return False
        listed = [
            {"id": tab, "type": "page", "url": url} for tab, url in self.browsers.tabs[port].items()
        ]
        tab = choose_tab(listed, target, self.tab_id, may_replace=self.may_replace_tab)
        assert tab is not None
        self.tab_id = tab["id"]
        self.at = port, tab["id"]
        return True

    def is_connected(self) -> bool:
        return self.at is not None and self.at[1] in self.browsers.tabs.get(self.at[0], {})

    async def disconnect(self) -> None:
        self.at = None

    async def capture_tree(self, _options: Any = None) -> AccessibilitySnapshot:
        assert self.at is not None
        if not self.browsers.capture_succeeds:
            raise RuntimeError("The tree could not be read")
        url = self.browsers.tabs[self.at[0]][self.at[1]]
        if self.at[1] in self.browsers.hold:
            await self.browsers.hold[self.at[1]].wait()
        root = AccessibilityNode(
            ref="@e0",
            role=AccessibilityRole.DOCUMENT,
            name=self.browsers.page_name,
            is_interactive=True,
        )
        # In the order of a page: what holds or labels a control comes before it
        self.nodes = {
            "@e0": root,
            "": AccessibilityNode(ref="", role=AccessibilityRole.STATIC_TEXT, name="Only read"),
            "label": AccessibilityNode(ref="", role=AccessibilityRole.STATIC_TEXT, name="Email"),
            "@d1": AccessibilityNode(
                ref="@d1", role=AccessibilityRole.DIALOG, name="Pay", is_interactive=True
            ),
            "@e1": AccessibilityNode(
                ref="@e1", role=AccessibilityRole.BUTTON, name="Pay", is_interactive=True
            ),
            "@e2": AccessibilityNode(
                ref="@e2", role=AccessibilityRole.TEXTBOX, name="Email", is_interactive=True
            ),
        }
        root.children = [node for ref, node in self.nodes.items() if ref != "@e0"]
        return AccessibilitySnapshot(
            root=root,
            timestamp=0,
            backend=AccessibilityBackend.CDP,
            url=url,
            title=url,
            total_nodes=2,
            interactive_nodes=2,
        )

    def to_ai_context(self, *_args: Any, **_options: Any) -> str:
        return ""

    async def find_nodes(self, selector: Any) -> list[AccessibilityNode]:
        roles = selector.role if isinstance(selector.role, list) else [selector.role]
        return [
            node
            for node in self.nodes.values()
            if (selector.role is None or node.role in roles)
            and (selector.name is None or node.name == selector.name)
            and (selector.name_contains or "") in (node.name or "")
        ]

    async def get_node_by_ref(self, ref: str) -> AccessibilityNode | None:
        return self.nodes.get(ref)

    def _act(self, what: str, ref: str, *more: Any) -> bool:
        assert self.is_connected() and self.at is not None
        self.browsers.acts.append((what, *self.at, ref, *more))
        return self.browsers.act_succeeds

    async def click_by_ref(self, ref: str) -> bool:
        return self._act("click", ref)

    async def focus_by_ref(self, ref: str) -> bool:
        return self._act("focus", ref)

    async def type_by_ref(self, ref: str, text: str, *, clear_first: bool = False) -> bool:
        return self._act("type", ref, text, clear_first)

    async def press_enter(self) -> bool:
        return self._act("enter", "")


def action_on(kind: str, config: dict[str, Any] | None = None, **target: Any) -> dict[str, Any]:
    """An action on an accessibility target: the Pay button, unless it names another."""
    named = {} if "ref" in target else {"name": "Pay"}
    accessibility = {"type": "accessibility", **named, **target}
    return {"id": "a", "type": kind, "config": {"target": accessibility, **(config or {})}}


class Bridge:
    """A GUIAutomation whose logs, errors and calls of the library are kept."""

    def __init__(self) -> None:
        self.logs: list[str] = []
        self.errors: list[str | None] = []
        # What the library was asked for, which has the real mouse
        self.library: list[str] = []
        # All that the events of the actions told, and the timeline
        self.events: list[str] = []
        self.timeline: list[dict[str, Any]] = []
        self.gui = GUIAutomation(
            emit_log_fn=lambda _level, message: self.logs.append(message),
            emit_tree_event_fn=self._note,
            execution_tree=ExecutionTree(),
            unified_data_collector=UnifiedDataCollector(None),
            action_executor=self,
            state_executor=None,
            workflows={},
            images={},
            get_image_name_fn=lambda _image: None,
            get_action_definition_fn=lambda _type: SimpleNamespace(
                is_expandable=False, to_dict=dict
            ),
        )

        self.gui.set_timeline_capture_fn(self.timeline.append)

    def _note(self, event: str, node: Any, data: Any) -> None:
        self.events.append(repr((event, node.to_dict(include_children=False), data)))
        if event != "action_started":
            self.errors.append(node.error)

    async def execute_action(self, _action: Any) -> bool:
        self.library.append("execute_action")
        return True

    async def click_at(self, _location: Any) -> None:
        self.library.append("click_at")

    async def run(self, kind: str, config: dict[str, Any] | None = None, **target: Any) -> str:
        """Run an action, and get why it failed or an empty text."""
        success = await self.gui.execute_action(action_on(kind, config, **target))
        assert success is (self.errors[-1] is None)
        return self.errors[-1] or ""


def in_bridge(work: Callable[[Bridge], Awaitable[None]]) -> Bridge:
    bridge = Bridge()

    async def steps() -> None:
        try:
            await work(bridge)
        finally:
            await bridge.gui._get_accessibility_service().disconnect()

    asyncio.run(steps())
    return bridge
