"""The primary screen of the capture tool: whose clicks count, and what is pictured."""

from types import SimpleNamespace
from unittest.mock import MagicMock

import pytest

from services.capture_tool_service import (
    CaptureToolService,
    ManualClickListener,
    ScreenSelection,
    ScreenshotCaptureSettings,
)


def _monitor(index: int, x: int, is_primary: bool) -> SimpleNamespace:
    return SimpleNamespace(index=index, x=x, y=0, width=100, height=50, is_primary=is_primary)


def _service(marked: bool) -> CaptureToolService:
    """A capture tool set to the primary screen, which is the second monitor."""
    monitors = [_monitor(0, 0, False), _monitor(1, 100, marked)]
    service = CaptureToolService()
    service.settings = ScreenshotCaptureSettings(
        enabled=True,
        manual_clicks_enabled=True,
        output_folder="unused",
        base_image_name="shot",
        screens=ScreenSelection(type="primary"),
        capture_timings=[0],
    )
    service.mss_capture = MagicMock()
    service.mss_capture.get_monitors.return_value = monitors
    service.mss_capture.get_primary_monitor.return_value = monitors[1]
    return service


@pytest.mark.parametrize("marked", [True, False], ids=["marked", "none-marked"])
def test_clicks_on_the_primary_screen_count_whether_or_not_the_system_marks_one(marked: bool):
    """macOS, and some Linux displays, mark no monitor as the primary one."""
    bounds = ManualClickListener(_service(marked))._get_screen_bounds()

    assert bounds == [{"x": 100, "y": 0, "width": 100, "height": 50}]


def test_the_picture_of_the_primary_screen_is_of_that_monitor_alone():
    service = _service(marked=True)

    images = service._capture_screens()

    # Without a monitor the library pictures the whole desktop
    service.mss_capture.capture_screen.assert_called_once_with(1)
    assert images == [service.mss_capture.capture_screen.return_value]
