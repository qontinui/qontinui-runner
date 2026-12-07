"""E-DR1 composer witness: the VT rendering of a pane's `GET /terminals/{id}/buffer`
bytes, reduced to the composer row's state: Clear | Draft | Unknown.

Plan 2026-10-28-one-session-lifecycle-authority Phase 5 (architecture SIG-12 / axis I,
interim source). It is a POSITIVE witness only:

  Clear   -- exactly one Claude Code composer is on screen (a `❯` row between two
             horizontal rules), every cell after the prompt glyph is blank or DIM
             (SGR 2: Claude Code's placeholder hint), and the visible cursor sits at
             the first input cell of the first composer row.
  Draft   -- that composer holds at least one non-blank, non-dim cell.
  Unknown -- anything else: no composer, more than one, a hidden or misplaced cursor
             over a blank row, an unreadable/undecodable buffer, a truncated buffer
             with no full-redraw anchor in what was retained.

Unknown is never Clear and never Draft. Nothing here writes to the pane.
"""
from __future__ import annotations

import base64
import json
import urllib.error
import urllib.request
from dataclasses import dataclass, field

import pyte

PROMPT_GLYPHS = ("❯", ">")  # Claude Code 2.1.x draws U+276F; '>' on older builds
RULE = "─"
# Byte sequences after which the screen below the cursor is fully redrawn by
# Claude Code: alt-screen enter (fullscreen renderer), full clear, terminal reset.
ANCHORS = (b"\x1b[?1049h", b"\x1b[2J", b"\x1bc")
# Selftest-only mutation switches (each must turn a selftest cell red).
MUTATIONS: set = set()


class _DimScreen(pyte.Screen):
    """pyte drops SGR 2 (faint). Claude Code renders its placeholder hint dim, so the
    witness needs it: SGR 2 is carried in the Char's otherwise-unused `blink` slot
    (SGR 5 is mapped to nothing here, so the slot only ever means DIM)."""

    def select_graphic_rendition(self, *attrs, **kwargs):  # noqa: D401
        if "no_dim" in MUTATIONS:
            return super().select_graphic_rendition(*attrs, **kwargs)
        attrs = list(attrs) or [0]
        dim = bool(self.cursor.attrs.blink)
        for a in attrs:  # SGR parameters apply left to right
            if a == 0 or a == 22:
                dim = False
            elif a == 2:
                dim = True
        rest = [a for a in attrs if a not in (2, 5, 25)]
        if rest:
            super().select_graphic_rendition(*rest, **kwargs)
        self.cursor.attrs = self.cursor.attrs._replace(blink=dim)


@dataclass
class Reading:
    state: str  # Clear | Draft | Unknown
    reason: str
    text: str = ""
    detail: dict = field(default_factory=dict)

    def as_dict(self):
        return {"state": self.state, "reason": self.reason, "text": self.text, "detail": self.detail}


def _is_rule(line: str) -> bool:
    s = line.strip()
    return len(s) >= 20 and s.count(RULE) >= 0.9 * len(s)


def render(data: bytes, cols: int, rows: int) -> _DimScreen:
    sc = _DimScreen(cols, rows)
    st = pyte.ByteStream(sc)
    st.feed(data)
    return sc


def classify_bytes(data: bytes, cols: int, rows: int, start_offset: int = 0) -> Reading:
    if not data:
        return Reading("Unknown", "empty_buffer")
    replay = data
    anchored = None
    if start_offset > 0 and "no_anchor_rule" not in MUTATIONS:
        # The ring dropped the stream's head. Replay only from the last full-redraw
        # anchor; with none retained, the emulator's starting state is unknown.
        idx = max((data.rfind(a) for a in ANCHORS), default=-1)
        if idx < 0:
            return Reading("Unknown", "truncated_without_anchor", detail={"start_offset": start_offset})
        replay = data[idx:]
        anchored = idx
    try:
        sc = render(replay, cols, rows)
    except Exception as e:  # emulator failure is unreadable, never empty
        return Reading("Unknown", f"render_error:{type(e).__name__}")
    lines = sc.display
    cands = []
    for y, line in enumerate(lines):
        st = line.lstrip(" ")
        if st[:1] in PROMPT_GLYPHS and (len(line) - len(st)) == 0:
            # composer: a rule above (directly), and a rule below the composer block
            if "no_rule_above" not in MUTATIONS and (y == 0 or not _is_rule(lines[y - 1])):
                continue
            end = None
            for yy in range(y + 1, min(rows, y + 60)):
                if _is_rule(lines[yy]):
                    end = yy
                    break
                # continuation rows of a multi-line draft are indented, never another prompt
                if lines[yy][:1].strip():
                    end = None
                    break
            if end is None:
                continue
            cands.append((y, end))
    detail = {"cursor": [sc.cursor.x, sc.cursor.y], "cursor_hidden": bool(sc.cursor.hidden),
              "candidates": cands, "anchored_at": anchored}
    if not cands:
        return Reading("Unknown", "no_composer", detail=detail)
    if len(cands) > 1 and "first_candidate" not in MUTATIONS:
        return Reading("Unknown", "ambiguous_composer", detail=detail)
    y0, y1 = cands[0]
    normal, dim = [], []
    for y in range(y0, y1):
        row = sc.buffer[y]
        for x in range(2, cols):
            ch = row[x]
            if ch.data.strip() and ch.data != "\xa0":
                (dim if ch.blink else normal).append((x, y, ch.data))
    text = "\n".join(lines[y][2:].rstrip() for y in range(y0, y1)).strip("\n")
    if normal:
        return Reading("Draft", "text_on_input_row", text=text, detail={**detail, "rows": [y0, y1]})
    at_start = (not sc.cursor.hidden) and sc.cursor.y == y0 and sc.cursor.x == 2
    if "no_cursor_rule" in MUTATIONS:
        at_start = True
    if at_start:
        return Reading("Clear", "blank_input_cursor_at_start" if not dim else "placeholder_only_cursor_at_start",
                       text="", detail={**detail, "rows": [y0, y1], "dim_cells": len(dim)})
    return Reading("Unknown", "blank_input_cursor_not_at_start", detail={**detail, "rows": [y0, y1]})


def classify_pane(base: str, terminal_id: str, cols: int, rows: int, timeout: float = 15.0) -> Reading:
    """Read `GET /terminals/{id}/buffer` (default base64 shape) and classify it.
    Every transport, status or decode failure is Unknown."""
    url = f"{base}/terminals/{terminal_id}/buffer"
    try:
        with urllib.request.urlopen(url, timeout=timeout) as r:
            body = json.loads(r.read())
    except urllib.error.HTTPError as e:
        return Reading("Unknown", f"http_{e.code}")
    except Exception as e:
        return Reading("Unknown", f"transport:{type(e).__name__}")
    try:
        inner = body["data"]
        data = base64.b64decode(inner["data"], validate=True)
        start = int(inner.get("start_offset") or 0)
    except Exception as e:
        return Reading("Unknown", f"undecodable:{type(e).__name__}")
    r = classify_bytes(data, cols, rows, start)
    r.detail["start_offset"] = start
    r.detail["bytes"] = len(data)
    return r
