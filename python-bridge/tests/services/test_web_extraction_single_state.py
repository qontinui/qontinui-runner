"""Tests for the state machine that is built without the library's builder."""

from qontinui.json_executor.config_parser import QontinuiConfig

from services.web_extraction_service import _single_state

BOX = {"x": 10, "y": 900, "width": 80, "height": 20}


def test_the_config_format_accepts_the_state_and_limits_no_image_to_its_page_box():
    states = _single_state([{"id": "e1", "text": "Log in", "bbox": BOX}])

    config = QontinuiConfig.model_validate(
        {
            "version": "2.0.0",
            "metadata": {"name": "extracted"},
            "images": [],
            "workflows": [],
            "states": states,
            "transitions": [],
        }
    )

    [state_image] = config.states[0].identifying_images
    assert state_image.name == "Log in"
    assert state_image.search_regions == []
    assert state_image.patterns[0].search_regions == []


def test_an_image_keeps_the_place_of_its_element_on_the_page():
    [state] = _single_state([{"id": "e1", "text": "Log in", "bbox": BOX}])

    assert state["stateImages"][0]["bbox"] == BOX
