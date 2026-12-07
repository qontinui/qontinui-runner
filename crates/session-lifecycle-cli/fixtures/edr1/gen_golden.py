"""Generate golden.jsonl: E-DR1's own witness (witness.py, through pyte 0.8.2)
over the two captured Claude Code 2.1.332 panes, for the Rust port's parity
cells (src/witness/tests.rs `golden_parity_with_pyte`).

Usage (from a throwaway venv holding exactly pyte==0.8.2):
    python -I gen_golden.py > golden.jsonl

Sampling rule, per pane capture, at 120x40 (the panes' size):
  * end points: every frame start (each `ESC [ H`, where a buffer read can land
    between two of the fullscreen renderer's frames) plus the end of the
    capture;
  * at each end point e, three readings:
      full        bytes[0:e], start_offset 0;
      anchored    bytes[c:e], start_offset c, c = max(1, first_anchor // 2):
                  a dropped head that still retains the full-redraw anchor
                  (emitted only when that anchor lies wholly inside [c, e));
      unanchored  bytes[c:e], start_offset c, c = the first frame start after
                  the capture's LAST anchor, i.e. a ring rotated past every
                  anchor (emitted only when c < e).
Every reading pyte produced is recorded; a Python exception is recorded as
state Unknown with reason `exception:<class>`.
"""
import json
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)  # -I drops the script dir from sys.path

import pyte  # noqa: E402
import wcwidth  # noqa: E402
import witness  # noqa: E402

PANES = [
    "pane-4ee3883d-161f-4124-ac80-6486b7b9edfd.bin",
    "pane-d1072be4-9c2c-4fd3-a06e-c135583d7dfd.bin",
]
COLS, ROWS = 120, 40
FRAME = b"\x1b[H"


def reading(data, start_offset):
    try:
        r = witness.classify_bytes(data, COLS, ROWS, start_offset)
        return r.state, r.reason
    except Exception as e:  # pyte's display() can raise outside witness's try
        return "Unknown", f"exception:{type(e).__name__}"


def positions(data, needle):
    out, i = [], data.find(needle)
    while i >= 0:
        out.append(i)
        i = data.find(needle, i + 1)
    return out


def main():
    sys.stdout.reconfigure(encoding="utf-8", newline="\n")
    print(json.dumps({"meta": {
        "generator": "fixtures/edr1/gen_golden.py",
        "python": sys.version.split()[0],
        "pyte": getattr(pyte, "__version__", "0.8.2"),
        "wcwidth": getattr(wcwidth, "__version__", "?"),
        "cols": COLS, "rows": ROWS,
    }}))
    for name in PANES:
        data = open(os.path.join(HERE, name), "rb").read()
        frames = positions(data, FRAME)
        ends = sorted(set(f for f in frames if f > 0) | {len(data)})
        anchors = [(i, len(a)) for a in witness.ANCHORS for i in positions(data, a)]
        first_anchor = min(i for i, _ in anchors)
        first_anchor_end = min(i + n for i, n in anchors if i == first_anchor)
        last_anchor = max(i for i, _ in anchors)
        anchored_cut = max(1, first_anchor // 2)
        after_last = [f for f in frames if f > last_anchor]
        unanchored_cut = after_last[0] if after_last else None
        for e in ends:
            rows = [("full", 0, 0)]
            if anchored_cut <= first_anchor and first_anchor_end <= e:
                rows.append(("anchored", anchored_cut, anchored_cut))
            if unanchored_cut is not None and unanchored_cut < e:
                rows.append(("unanchored", unanchored_cut, unanchored_cut))
            for kind, cut, so in rows:
                state, reason = reading(data[cut:e], so)
                print(json.dumps({"fixture": name, "kind": kind, "cut": cut, "end": e,
                                  "start_offset": so, "state": state, "reason": reason}))


if __name__ == "__main__":
    main()
