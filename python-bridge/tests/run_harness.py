"""Drive the bridge's real ``start`` / ``stop`` / ``execute_workflow`` in a test.

Everything in ``python-bridge/`` is the real code. The ``qontinui`` library is replaced
whether or not it is installed, so the same tests run in the light environment and beside
the library: its registry is a table, its other modules are inert, and its action executor
is ``StandInActionExecutor``, whose steps are functions the test supplies.

The bridge's standard output is a ``Wire``: it splits what the bridge writes into lines as
the runner does, and lets a test wait for a message instead of sleeping.
"""

from __future__ import annotations

import importlib
import importlib.abc
import importlib.machinery
import json
import logging
import sys
import threading
import time
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from pathlib import Path
from types import ModuleType, SimpleNamespace
from typing import Any
from unittest.mock import MagicMock, patch

BRIDGE_DIR = Path(__file__).resolve().parent.parent

# How long a test waits for something that must happen. Never reached by a passing test.
PATIENCE_SECONDS = 10.0

EXHAUSTED = "All retry attempts exhausted"

Message = dict[str, Any]


class Wire:
    """Standard output of the bridge, read line by line."""

    encoding = "utf-8"

    def __init__(self) -> None:
        self._changed = threading.Condition()
        self._pending = ""
        self.messages: list[Message] = []
        self.broken: list[str] = []

    def write(self, text: str) -> int:
        with self._changed:
            self._pending += text
            while "\n" in self._pending:
                line, self._pending = self._pending.split("\n", 1)
                if not line:
                    continue
                try:
                    self.messages.append(json.loads(line))
                except json.JSONDecodeError:
                    self.broken.append(line)
            self._changed.notify_all()
        return len(text)

    def flush(self) -> None:
        pass

    def wait_for(self, wanted: Callable[[Message], bool], what: str, count: int = 1) -> Message:
        """The ``count``-th message that is ``wanted``."""

        def found() -> list[Message]:
            return [m for m in self.messages if wanted(m)]

        with self._changed:
            assert self._changed.wait_for(lambda: len(found()) >= count, PATIENCE_SECONDS), (
                f"{what} did not come; got {[label(m) for m in self.messages]}"
            )
            return found()[count - 1]


def verdict(end: Message) -> tuple[Any, Any]:
    """What an end says about its run."""
    return end.get("status"), end.get("success")


def label(message: Message) -> str:
    """What a message is about, in one word: its tree event, its event or its type."""
    return str(message.get("event_type") or message.get("event") or message.get("type"))


def run_number(message: Message) -> str | None:
    """The run a message names, from where its kind carries it."""
    carrier = message if message["type"] == "tree_event" else message["data"]
    return carrier.get("run_number")


class StandInActionExecutor:
    """The library's action executor, as far as the bridge can see it.

    Like the real one it catches a step's error, reports it as an ``action_execution``
    event through ``_emit_event`` and returns ``False``.
    """

    last_find_location = None

    def __init__(self) -> None:
        self.steps: dict[str, Callable[[], bool]] = {}
        self.done: list[str] = []
        # The real one hands bound methods to its sub-executors at construction.
        self.context = SimpleNamespace(emit_event=self._emit_event)

    def _emit_event(self, event_name: str, data: dict[str, Any]) -> None:
        event = {"type": "event", "event": event_name, "timestamp": 0, "sequence": 0, "data": data}
        print(json.dumps(event), flush=True)

    def report(self, action: Any, success: bool, **data: Any) -> None:
        self._emit_event(
            "action_execution",
            {"action_type": action.type, "action_id": action.id, "success": success, **data},
        )

    async def execute_action(self, action: Any) -> bool:
        try:
            succeeded = self.steps.get(action.id, lambda: True)()
        except Exception as e:
            self.report(action, False, error=str(e), attempts=1)
            return False
        finally:
            self.done.append(action.id)
        self.report(action, succeeded, **({} if succeeded else {"error": EXHAUSTED}))
        return succeeded


class Blocker:
    """A step that stays inside the library until the test lets it go."""

    def __init__(self) -> None:
        self.entered = threading.Event()
        self.release = threading.Event()

    def __call__(self) -> bool:
        self.entered.set()
        assert self.release.wait(PATIENCE_SECONDS * 3), "nobody let the step go"
        return True

    def wait_entered(self) -> None:
        assert self.entered.wait(PATIENCE_SECONDS), "the step did not start"


class _InertLibrary(importlib.abc.MetaPathFinder, importlib.abc.Loader):
    """Serves every ``qontinui`` module as one whose names are all mocks."""

    def find_spec(self, name: str, path: Any, target: Any = None) -> Any:
        if name == "qontinui" or name.startswith("qontinui."):
            return importlib.machinery.ModuleSpec(name, self, is_package=True)
        return None

    def create_module(self, spec: Any) -> ModuleType:
        module = ModuleType(spec.name)
        names: dict[str, Any] = {}

        def attribute(name: str) -> Any:
            if name.startswith("__"):
                raise AttributeError(name)
            return names.setdefault(name, MagicMock(name=f"{spec.name}.{name}"))

        module.__getattr__ = attribute  # type: ignore[method-assign]
        return module

    def exec_module(self, module: ModuleType) -> None:
        pass


def _bridge_module_names() -> set[str]:
    top_level = {p.stem for p in BRIDGE_DIR.glob("*.py")}
    packages = {p.parent.name for p in BRIDGE_DIR.glob("*/__init__.py")}
    return top_level | packages


@contextmanager
def bridge_modules() -> Iterator[SimpleNamespace]:
    """The bridge's modules, imported afresh against the inert library."""
    # Only these: a C extension such as cv2 cannot be imported a second time.
    replaced = _bridge_module_names() | {"qontinui"}

    def take_out() -> dict[str, ModuleType]:
        names = [name for name in sys.modules if name.split(".")[0] in replaced]
        return {name: sys.modules.pop(name) for name in names}

    before = take_out()
    finder = _InertLibrary()
    root_level = logging.getLogger().level
    with patch.object(sys, "path", [*sys.path]):
        # They change the process or read this machine's data at import.
        sys.modules["os_trust"] = ModuleType("os_trust")
        sys.modules["state_machine_persistence"] = None  # type: ignore[assignment]
        sys.meta_path.insert(0, finder)
        try:
            executor = importlib.import_module("qontinui_executor")
            # The services import all or none; the ones a run needs are taken one by one,
            # so that an environment without the machine-learning stack has them too.
            for module_name, class_name in (
                ("gui_automation", "GUIAutomation"),
                ("services.screenshot_service", "ScreenshotService"),
                ("services.unified_data_collector", "UnifiedDataCollector"),
            ):
                module = importlib.import_module(module_name)
                setattr(executor, class_name, getattr(module, class_name))
            yield SimpleNamespace(
                executor=executor,
                gui=sys.modules["gui_automation"],
                core=importlib.import_module("executor_core"),
            )
        finally:
            sys.meta_path.remove(finder)
            logging.getLogger().setLevel(root_level)
            take_out()
            sys.modules.update(before)


def step(step_id: str, name: str | None = None, kind: str = "CLICK", **config: Any) -> Message:
    action: Message = {"id": step_id, "type": kind, "config": config}
    return action if name is None else {**action, "name": name}


def configuration(*steps: Message, **more: Any) -> Message:
    """A configuration whose workflow ``wf`` ("Check out") has these steps."""
    workflows = [{"id": "wf", "name": "Check out", "actions": list(steps)}]
    return {
        "metadata": {"name": "Shop", "projectId": "project-1"},
        "states": [{"id": "s1", "name": "Home"}, {"id": "s2", "name": "Cart"}],
        "transitions": [{"id": "t1"}],
        **more,
        "workflows": workflows + more.get("workflows", []),
    }


class Bridge:
    """One bridge process, driven by the runner's commands."""

    def __init__(self, modules: SimpleNamespace, wire: Wire, folder: Path) -> None:
        self.modules = modules
        self.wire = wire
        self.folder = folder
        self.library = StandInActionExecutor()
        self.state_executor = MagicMock(action_executor=self.library, current_state=None)
        self.state_executor.get_active_states.return_value = []
        self._threads_before = set(threading.enumerate())
        self._blockers: list[Blocker] = []

        self._stdout_before = sys.stdout
        # Some of the bridge keeps the standard output it finds when it is built.
        sys.stdout = wire
        core = modules.core
        core.StateExecutor = MagicMock(return_value=self.state_executor)
        core.registry = MagicMock()
        core.registry.get_all_workflow_ids.return_value = []
        core.registry.get_workflow.return_value = None
        modules.gui.registry = core.registry
        self.navigation = modules.executor.navigation_api
        self.executor = modules.executor.QontinuiExecutor()
        # The library's looks reach the bridge through the translator's callbacks.
        self.translator = self.executor.event_translator
        # A step in progress gets this long after a stop or the limit.
        self.executor.stop_grace_seconds = PATIENCE_SECONDS

    def command(self, name: str, **params: Any) -> Message:
        # Again: pytest puts its own capture back between a fixture and the test body.
        sys.stdout = self.wire
        return self.executor.handle_command({"command": name, "params": params})

    def load(self, config: Message) -> Message:
        path = self.folder / "configuration.json"
        path.write_text(json.dumps(config), encoding="utf-8")
        answer = self.command("load", config_path=str(path))
        if self.executor.gui_automation:
            self.executor.gui_automation.pause_between_steps_seconds = 0.0
        return answer

    def start(self, workflow_id: str = "wf", **params: Any) -> Message:
        return self.command("start", workflow_id=workflow_id, **params)

    def blocker(self, step_id: str) -> Blocker:
        blocker = Blocker()
        self._blockers.append(blocker)
        self.library.steps[step_id] = blocker
        return blocker

    def navigates(self, step_id: str, workflow_id: str) -> list[Message]:
        """Have a step navigate as the library does: it calls the bridge, and waits.

        Returns the answers the library got, filled in as they come.
        """
        answers: list[Message] = []

        def through_a_transition() -> bool:
            transition = {"transition_id": f"by-{step_id}", "transition_name": "Transition"}
            answers.append(self.executor.execute_workflow(workflow_id, transition))
            return bool(answers[-1]["success"])

        self.library.steps[step_id] = through_a_transition
        return answers

    def look(self, image: str, found: bool) -> None:
        """What the library reports when it has searched the screen for an image."""
        self.translator.on_match_attempted(
            SimpleNamespace(data={"image_id": "img", "pattern_name": image, "found": found})
        )

    # -- what the runner hears ----------------------------------------------

    def ends(self) -> list[Message]:
        return [m["data"] for m in self.wire.messages if label(m) == "execution_completed"]

    def wait_end(self, count: int = 1) -> Message:
        """The data of the ``count``-th end that is announced."""
        end = self.wire.wait_for(
            lambda m: label(m) == "execution_completed", f"end no. {count} of a run", count
        )
        return end["data"]

    def gives_up_after(self, monkeypatch: Any, happened: Callable[[], Any]) -> None:
        """A limit outside a run is reached once this has happened, and not by the clock."""
        monkeypatch.setattr(self.modules.executor, "wait", lambda _asked, timeout: happened())

    def wait_until(self, happened: Callable[[], bool], what: str) -> None:
        """Wait for something the bridge sends no message about."""
        deadline = time.monotonic() + PATIENCE_SECONDS
        while not happened():
            assert time.monotonic() < deadline, f"waited in vain for {what}"
            time.sleep(0.005)

    def settle(self) -> None:
        """Wait until every run's threads have finished: nothing more can be announced."""
        for blocker in self._blockers:
            blocker.release.set()
        # These two kinds stay: the loop's, and those that carry out one step after another.
        step_threads = self.executor._step_threads
        stay = {self.executor._async_thread, *step_threads.threads}
        for thread in set(threading.enumerate()) - self._threads_before - stay:
            if thread in step_threads.threads:
                continue  # Made since
            self.wait_until(lambda t=thread: t.ident is not None, f"{thread.name} to start")
            thread.join(PATIENCE_SECONDS)
            assert not thread.is_alive(), f"{thread.name} did not finish"
        self.wait_until(lambda: step_threads.all_free, "the last step to return")
        last = self.executor._last_work
        self.wait_until(lambda: last is None or last.returned, "the last command to return")

    def only_end(self) -> Message:
        """The end of the one run there was, once nothing more can come."""
        self.wait_end()
        self.settle()
        assert len(self.ends()) == 1, f"more than one end: {self.ends()}"
        return self.ends()[0]

    def steps(self) -> list[Message]:
        """The events that ended a step, in the order they were sent."""
        return [
            m
            for m in self.wire.messages
            if m["type"] == "tree_event" and label(m) in ("action_completed", "action_failed")
        ]

    def close(self) -> None:
        # Not under a failing test's name, and not on the next test's wire.
        self.settle()
        if sys.stdout is self.wire:
            sys.stdout = self._stdout_before
        loop = self.executor._async_loop
        if loop is not None:
            loop.call_soon_threadsafe(loop.stop)
