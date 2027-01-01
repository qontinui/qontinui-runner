"""The library reads the project that the runner stores for ``/rag/import``.

The runner saves the document it received (``src-tauri/src/rag/storage.rs``,
``a_saved_config_is_the_document_that_was_imported``, on this same fixture), and the
bridge hands that file to ``ConfigParser``. Plan
``2027-01-01-the-runners-rag-import-keeps-every-action-setting``.
"""

import json
from pathlib import Path

from qontinui.json_executor.config_parser import ConfigParser

PROJECT = Path(__file__).parent / "fixtures" / "rag_import_project.json"


def test_an_imported_project_keeps_its_action_settings():
    config = ConfigParser().parse_config(json.loads(PROJECT.read_text(encoding="utf-8")))

    (action,) = config.workflows[0].actions
    assert action.base.pause_before_begin == 250
    assert action.execution.retry_count == 2

    (state_image,) = config.states[0].identifying_images
    assert state_image.monitors == []
    assert state_image.patterns[0].image_id == "image-1"
