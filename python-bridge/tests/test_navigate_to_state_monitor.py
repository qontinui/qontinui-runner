"""``navigate_to_state`` searches the monitor the request names, or all of them.

The command enters where the runner's does, in ``handle_command``; only the library's
``open_states`` is replaced.
"""

import threading
from unittest.mock import MagicMock

import pytest

import qontinui_executor
from qontinui_executor import QontinuiExecutor


@pytest.fixture
def searched(monkeypatch):
    """Record each ``open_states`` call as ``(identifiers, monitor_index)``."""
    calls = []

    def open_states(state_identifiers, monitor_index=None):
        calls.append((state_identifiers, monitor_index))
        return True

    monkeypatch.setattr(qontinui_executor.navigation_api, "open_states", open_states)
    monkeypatch.setattr(qontinui_executor, "QONTINUI_AVAILABLE", True)
    return calls


def _executor():
    executor = QontinuiExecutor.__new__(QontinuiExecutor)
    executor.event_manager = MagicMock()
    executor.gui_automation = MagicMock()
    executor.executor_core = MagicMock()
    executor.executor_core.state_executor = None
    executor._navigation_sequence = 0
    executor._run_lock = threading.RLock()
    executor._navigating = False
    return executor


@pytest.mark.parametrize(
    ("extra", "monitor_index"),
    [({}, None), ({"monitor_index": 1}, 1), ({"monitor_index": 0}, 0)],
    ids=["absent-searches-all", "monitor-1", "monitor-0"],
)
def test_navigation_searches_the_requested_monitor(searched, extra, monitor_index):
    result = _executor().handle_command(
        {"command": "navigate_to_state", "params": {"target_state_id": "Login", **extra}}
    )

    assert result["success"] is True
    assert searched == [(["Login"], monitor_index)]
