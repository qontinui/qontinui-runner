"""Regions and locations are registered where they were drawn, or not at all.

An exported region carries its rectangle under ``bounds`` or as top-level fields.
The bridge used to read only the top-level fields, so a region with ``bounds``
alone was registered as ``(0, 0, 0, 0)``.
"""

import json
from typing import Any

import pytest
from qontinui import registry

from executor_core import ExecutorCore

DRAWN = {"x": 100, "y": 200, "width": 50, "height": 30}
OTHER = {"x": 1, "y": 2, "width": 3, "height": 4}


@pytest.fixture(autouse=True)
def _clean_registry():
    registry.clear_regions()
    registry.clear_locations()
    yield
    registry.clear_regions()
    registry.clear_locations()


@pytest.fixture
def logs() -> list[tuple[str, str]]:
    return []


@pytest.fixture
def core(logs) -> ExecutorCore:
    return ExecutorCore(
        emit_log_fn=lambda level, message: logs.append((level, message)),
        emit_event_fn=lambda *_args, **_kwargs: None,
    )


def _load(core: ExecutorCore, *, regions=(), locations=()) -> None:
    core.config = {
        "states": [
            {"id": "s1", "name": "S", "regions": list(regions), "locations": list(locations)}
        ]
    }
    core._process_state_regions_and_locations()


def _region(**fields: Any) -> dict[str, Any]:
    return {"id": "r1", "name": "Submit area", **fields}


def _location(**fields: Any) -> dict[str, Any]:
    return {"id": "l1", "name": "Click point", "x": 300, "y": 400, **fields}


def _fields_of(entry: dict[str, Any], expected: dict[str, Any]) -> dict[str, Any]:
    """Only the fields the bridge sets: newer libraries store more in every entry."""
    return {field: entry[field] for field in expected}


def _errors(logs) -> list[str]:
    return [message for level, message in logs if level == "error"]


@pytest.mark.parametrize(
    "fields",
    [
        pytest.param({"bounds": DRAWN}, id="bounds-only"),
        pytest.param(DRAWN, id="top-level-only"),
        pytest.param({"bounds": DRAWN, **OTHER}, id="bounds-wins"),
        pytest.param({"bounds": None, **DRAWN}, id="null-bounds"),
        pytest.param({"bounds": {"x": 9, "y": 9}, **DRAWN}, id="incomplete-bounds"),
    ],
)
def test_region_is_registered_with_the_rectangle_that_was_drawn(core, logs, fields):
    _load(core, regions=[_region(**fields)])

    expected = {**DRAWN, "monitors": None, "name": "Submit area"}
    assert _fields_of(registry.get_region("r1"), expected) == expected
    assert _errors(logs) == []


def test_region_at_the_origin_or_left_of_the_primary_monitor_is_registered(core, logs):
    _load(core, regions=[_region(bounds={"x": -1920, "y": 0, "width": 10, "height": 10})])

    region = registry.get_region("r1")
    assert (region["x"], region["y"]) == (-1920, 0)
    assert _errors(logs) == []


@pytest.mark.parametrize(
    "fields",
    [
        pytest.param({}, id="neither"),
        pytest.param({"x": 5, "y": 6}, id="no-size"),
        pytest.param({**DRAWN, "width": None}, id="null-width"),
        pytest.param({**DRAWN, "width": "50"}, id="text-width"),
        pytest.param({**DRAWN, "width": True}, id="boolean-width"),
    ],
)
def test_region_without_a_rectangle_is_not_registered_and_is_named(core, logs, fields):
    _load(core, regions=[_region(**fields), {"id": "r2", "bounds": DRAWN}])

    assert registry.get_region("r1") is None
    assert registry.get_region("r2") is not None
    (error,) = _errors(logs)
    assert "Submit area" in error and "r1" in error


def test_region_relative_to_an_image_is_not_registered_and_is_named(core, logs):
    _load(core, regions=[_region(bounds=DRAWN, referenceImageId="img-7")])

    assert registry.get_region("r1") is None
    (error,) = _errors(logs)
    assert "Submit area" in error and "r1" in error and "img-7" in error


def test_location_relative_to_an_image_is_not_registered_and_is_named(core, logs):
    _load(core, locations=[_location(referenceImageId="img-7")])

    assert registry.get_location("l1") is None
    (error,) = _errors(logs)
    assert "Click point" in error and "l1" in error and "img-7" in error


def test_a_relative_entry_with_no_image_chosen_says_so(core, logs):
    _load(core, locations=[_location(referenceImageId="pending")])

    assert registry.get_location("l1") is None
    (error,) = _errors(logs)
    assert "l1" in error and "no image was chosen" in error


@pytest.mark.parametrize("reference", [None, ""])
def test_an_empty_image_reference_does_not_make_an_entry_relative(core, logs, reference):
    _load(
        core,
        regions=[_region(bounds=DRAWN, referenceImageId=reference)],
        locations=[_location(referenceImageId=reference)],
    )

    assert registry.get_region("r1") is not None
    assert registry.get_location("l1") is not None
    assert _errors(logs) == []


def test_location_is_registered_where_it_was_placed(core, logs):
    _load(core, locations=[_location()])

    expected = {"x": 300, "y": 400, "monitors": None, "name": "Click point"}
    assert _fields_of(registry.get_location("l1"), expected) == expected
    assert _errors(logs) == []


@pytest.mark.parametrize("fields", [{"x": None}, {"y": "400"}])
def test_location_without_coordinates_is_not_registered_and_is_named(core, logs, fields):
    _load(core, locations=[_location(**fields)])

    assert registry.get_location("l1") is None
    (error,) = _errors(logs)
    assert "Click point" in error and "l1" in error


def test_monitors_are_passed_through(core):
    _load(
        core,
        regions=[_region(bounds=DRAWN, monitors=[1, 2])],
        locations=[_location(monitors=[2])],
    )

    assert registry.get_region("r1")["monitors"] == [1, 2]
    assert registry.get_location("l1")["monitors"] == [2]


@pytest.mark.parametrize(
    "second",
    [
        pytest.param({}, id="removed"),
        pytest.param(
            {
                "regions": [_region(bounds=DRAWN, referenceImageId="img-7")],
                "locations": [_location(referenceImageId="img-7")],
            },
            id="now-relative-to-an-image",
        ),
    ],
)
def test_a_reload_does_not_keep_the_previous_position(core, second):
    _load(core, regions=[_region(bounds=DRAWN)], locations=[_location()])
    assert registry.get_region("r1") is not None
    assert registry.get_location("l1") is not None

    _load(core, **second)

    assert registry.get_region("r1") is None
    assert registry.get_location("l1") is None


def test_loading_a_configuration_file_registers_its_regions(core, logs, tmp_path, monkeypatch):
    """Enter through ``load_configuration``, stopping after the registration step."""

    class StopLoadingError(Exception):
        pass

    def stop():
        raise StopLoadingError

    monkeypatch.setattr(core, "_configure_execution_mode", stop)
    config_path = tmp_path / "config.json"
    config_path.write_text(
        json.dumps({"states": [{"id": "s1", "name": "S", "regions": [_region(bounds=DRAWN)]}]}),
        encoding="utf-8",
    )

    core.load_configuration(str(config_path))

    region = registry.get_region("r1")
    assert {field: region[field] for field in DRAWN} == DRAWN
