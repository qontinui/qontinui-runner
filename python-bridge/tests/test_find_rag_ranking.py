"""find_rag ranks matches by appearance, never by comparing text embeddings.

An element's text embedding is MiniLM (384 values) and a segment's is CLIP
(512), so comparing them raised as soon as a described segment matched.
"""

import asyncio
import importlib
import sys
from pathlib import Path
from types import ModuleType, SimpleNamespace
from typing import Any

import numpy as np
import pytest
from PIL import Image


def _element(name: str, image_embedding: list[float]) -> SimpleNamespace:
    return SimpleNamespace(
        id=f"id-{name}",
        name=name,
        image_embedding=image_embedding,
        text_embedding=[1.0] * 384,
        text_description=name,
        element_type=None,
        state_id="state",
    )


class _Vectorizer:
    def __init__(self, enable_ocr: bool) -> None:
        pass

    def vectorize_screenshot(self, *args: Any, **kwargs: Any) -> list[SimpleNamespace]:
        return [
            SimpleNamespace(
                bbox=(0, 0, 4, 4),
                center=(2, 2),
                area=16,
                confidence=0.9,
                text_description="a blue button",
                ocr_text=None,
                mask=np.ones((4, 4)),
                image_embedding=[1.0, 0.0],
                text_embedding=[1.0] * 512,
            )
        ]

    def _cosine_similarity(self, a: list[float], b: list[float]) -> float:
        va, vb = np.array(a), np.array(b)
        # Raises ValueError when the lengths differ, as the library's does.
        return float(np.dot(va, vb) / (np.linalg.norm(va) * np.linalg.norm(vb)))


class _Index:
    def __init__(self, db: Any) -> None:
        pass

    async def list_all_elements(self) -> list[SimpleNamespace]:
        return [
            _element("near", [0.8, 0.6]),
            _element("exact", [1.0, 0.0]),
            _element("unlike", [0.0, 1.0]),
        ]


@pytest.fixture
def find_rag(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> ModuleType:
    rag: Any = ModuleType("qontinui.rag")
    rag.QdrantLocalDB = lambda path: SimpleNamespace(close=lambda: None)
    rag.RAGIndex = _Index
    rag.SegmentVectorizer = _Vectorizer
    package: Any = ModuleType("qontinui")
    package.rag = rag
    monkeypatch.setitem(sys.modules, "qontinui", package)
    monkeypatch.setitem(sys.modules, "qontinui.rag", rag)
    # The real one changes TLS for the whole process on import.
    monkeypatch.setitem(sys.modules, "os_trust", ModuleType("os_trust"))
    # Registered first so that teardown also drops the copy imported below.
    monkeypatch.setitem(sys.modules, "find_rag", ModuleType("find_rag"))
    del sys.modules["find_rag"]
    module = importlib.import_module("find_rag")

    (tmp_path / "embeddings").mkdir()
    (tmp_path / "embeddings" / "vector.qvdb").touch()
    monkeypatch.setattr(module, "get_rag_dir", lambda project_id: tmp_path)
    return module


def test_described_segment_is_ranked_by_visual_similarity(find_rag: ModuleType) -> None:
    result = asyncio.run(find_rag.find_elements("p", Image.new("RGB", (8, 8))))

    matches = result["segments"][0]["matches"]
    assert [m["element_name"] for m in matches] == ["exact", "near"]
    assert [m["combined_score"] for m in matches] == pytest.approx([1.0, 0.8])
    assert all(m["combined_score"] == m["visual_similarity"] for m in matches)
    assert all(m["text_similarity"] is None for m in matches)
