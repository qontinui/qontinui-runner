#!/usr/bin/env python3
"""One typed reader for every coord / qontinui-web / runner response envelope.

Import it (the `sys.path` idiom `scripts/lint-git-scope.py` uses)::

    sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "lib"))
    from envelope import load, EnvelopeUnknown, non_empty_str

    env = load(resp.text, door="GET /coord/agent-findings", source=url)
    rows, count, prov = env.require_collection("findings")
    value, path_used, prov = env.require_first_present(
        ("data.value", "data.result.value", "data"), accept=non_empty_str)

or run it (the bash twin `scripts/lib/envelope.sh` calls this when `jq` is
absent)::

    python scripts/lib/envelope.py require --door <d> --key data.value        < file
    python scripts/lib/envelope.py require --door <d> --first-of a,b,c --accept non-empty-str --raw
    python scripts/lib/envelope.py require --door <d> --collection findings [--allow-truncated] | --truncation findings
    python scripts/lib/envelope.py require --door <d> --mcp-text --key hits   < call-result

# The defect this exists for

A wrong-key read of a JSON envelope yields the same value as an empty
answer. `data.get("hits", [])` on a body whose rows sit under `records`
is `[]`; `$r.data.result.value` on a runner that answers `data.value` is
`$null`; `.finding_id` off `{"posted": true, "finding": {"finding_id": …}}`
is nothing. Every one of those was then PUBLISHED as a verdict — "no
findings", "runner signed out", "write DROPPED" — by a session that had
read the wrong key of a correct body (dossiers
`wrong-envelope-key-reads-as-absence`, `empty-read-published-as-verdict`;
plan `2026-09-03-wrong-key-reads-cannot-yield-a-silent-zero`).

So the rule this module enforces, and that check #48
(`scripts/lint-envelope-reads.py`) refuses new code without:

    A key that is ABSENT is UNKNOWN, never a default. The reader RAISES
    (or exits 3 with an `UNKNOWN:` line on stderr and NOTHING on stdout)
    naming the door, the path, the keys that ARE present at the failing
    level, and where the body came from.

A caller that ignores the exit code still cannot capture an empty string
as a value, because nothing is written to stdout on the UNKNOWN arm.

# Where the key names live (ONE home — the docs point here)

The per-key notes that used to be scattered over `/unattended`,
`/manual-test-coord`, `/cleanup-steward`, `/plan-steward` and `/gate` are
folded into this table. Read a body through `require_key` /
`require_collection` / `require_first_present` with the path named here;
do not re-derive it from a summary elsewhere.

| Door | Shape | Read it as |
|---|---|---|
| runner `ApiResponse` (every `:9876` HTTP door) | `{success, data, error?}` | `require_key(p, "data.<field>")`; `success: false` carries `error` |
| runner UI-Bridge mint, eval door (LIVE) | `{success, data: {value, type}}` | `require_first_present(p, ("data.value", "data.result.value", "data"), accept=non_empty_str)` — live first, boxed second, the invoke door's bare-string `data` last |
| runner UI-Bridge mint, invoke door | `{success, data: "<jwt>"}` | same tuple; the predicate is what lets the bare string win over the always-present `data` object |
| runner UI-Bridge `page/evaluate` | `{success, data: {result, error?}}` | `require_first_present(p, ("data.result", "result"))`; read `data.error` before calling an empty result "no answer" |
| runner UI-Bridge `/health` | `{success, data: {responsive, connectedTabs, buildId, …}}` | `require_key(p, "data.connectedTabs")` |
| runner UI-Bridge `control/snapshot` | `{success, data: {elements}}` or bare `{elements}` | `require_first_present(p, ("data.elements", "elements"))` |
| coord `POST /coord/agent-findings` | `{posted, finding: {finding_id, …}}` or `{posted: false, reason}` | `require_key(p, "posted")` FIRST; the id is `finding.finding_id`, nested — never `finding_id` off the envelope. `201` stored a row, `200` did not |
| coord `GET /coord/agent-findings` | `{count, findings, limit, resource_keys_applied, resource_keys_truncated, available}` | `require_key(p, "available")` BEFORE `require_collection(p, "findings")`; `available: false` is UNKNOWN, not zero |
| coord `GET /coord/agent-gates` | `{gates, shown, total, truncated, count}` | `require_collection(p, "gates")`; `count` = this page (`shown` is its older name), `total` is unpaged |
| coord `GET /coord/agent-work-units` | `{work_units, limit, offset, count}` | `require_collection(p, "work_units")` |
| coord `GET /coord/agent-work-units/<slug>` | `{…, delivery, citations, citations_error?, delivery_error?}` | read `delivery` BEFORE `citations`; an empty `citations` is trustworthy only when `citations_error` is absent; `delivery.evidence_complete: false` means `shipped` could not be ESTABLISHED |
| coord `GET /coord/agent-work-units/<slug>/citations` | `{work_unit_id, citations, count}` or `{citations_error}` | `require_collection(p, "citations")` |
| coord `GET /coord/agent-prompt-documents` | `{documents, total, count}` | `require_collection(p, "documents")` |
| coord `GET /coord/agent-questions/agent-pending` | `{questions, count, shown, total, truncated}` | `require_collection(p, "questions")` |
| coord `GET /coord/sessions/worktrees` | `{tenantId, sessions, reapStatusCounts, count, limit, nextCursor}` | `require_collection(p, "sessions")` (camelCase door) reads ONE PAGE, never the whole index: re-GET with `?limit=500&cursor=<nextCursor>` until `nextCursor` is null (an ABSENT key = a pre-cursor coord, one final page); a session can recur across pages, so merge by `sessionId`; `count`/`reapStatusCounts` are per-page; a walk you stop early must say it read a partial index |
| coord `GET /coord/alerts` | `{alerts, total_count, count}` | `require_collection(p, "alerts")`; `total_count` is the unpaged total |
| coord MCP `tools/call` (JSON-RPC) | `{jsonrpc, id, result}` or `{jsonrpc, id, error}` | `require_key(p, "error")` first — its presence IS the answer; then `require_key(p, "result")` |
| `coord-revive.sh call <tool> '<json>'` stdout (the MCP `result`) | `{content: [{type, text: "<the tool's body as a JSON STRING>"}], isError?}` | `unwrap_mcp_text(p, door)` (CLI `--mcp-text`, bash `envelope_mcp_body`) FIRST — the tool's own `{hits, count, …}` sits one JSON decode deeper; `isError: true` and a non-JSON `text` are UNKNOWN; a second item is UNKNOWN unless it is the runner proxy's `TENANT UNVERIFIED:` notice (dropped) — a `TENANT MISMATCH:` one is UNKNOWN. Then read the tool's row below |
| coord `coord_memory_search` | `{hits, vector_arm, live_row_count, query_echo, anchored_hits, anchored_hit_count, …}` — **no `count`** (measured live 2026-09-26; web `MemoryQueryResponse` declares none) | `require_key(p, "hits")` — NOT `require_collection`, which would answer UNKNOWN on the absent `count` every time. Beside a zero read `live_row_count` (this response's own tenant-wide denominator) and `vector_arm` (`skipped_no_embedding` is the normal case); a zero against `live_row_count > 0` is still a hypothesis until a control query returns rows |
| coord `coord_memory_overview` | `{row_count, corpus_complete, facets: {live_row_count, by_kind, by_scope} or null, …}` | `require_key(p, "facets.live_row_count")` — NESTED under `facets` (a top-level `live_row_count` read is the wrong-key defect); `facets: null` beside `corpus_complete: false` is UNKNOWN |
| web `GET /api/v1/memory/records` | `{records, next_cursor, count}` | `require_collection(p, "records")` |
| web `GET /api/v1/plan-library` | `{items, count, limit, shown, total, truncated, bound_kind, next_cursor, …}` (shared `BoundedReadMeta`) | `require_collection(p, "items")`; `total` counts from THIS page's start; walk `next_cursor` (sent back as `cursor`) |
| web `/plan-library/candidates`, `/followups` | `{items, total, count, truncated, bound_kind, next_cursor, …}` | `require_collection(p, "items")`; keyset, no `offset` |
| web `/plan-library/reconciliation` | `{items, total, count, truncated, bound_kind, next_cursor, …}` (`BoundedReadMeta`) | `require_collection(p, "items")`; follow `next_cursor` until null — page 1 is never the corpus |

`count` is REQUIRED by `require_collection`: absent is an `EnvelopeUnknown`
(the backend predates the phase that added it — that is unknown, not zero),
and a `count` that disagrees with `len(rows)` is an `EnvelopeUnknown` naming
both numbers. Pass `count_key="shown"` / `"total"` only for a door whose
page count is spelled that way AND whose semantics you have checked above.

# A page is not the corpus: the truncation half (the twin rule)

A bounded read answers a PAGE. Taken as the corpus, a truncated page is the
same defect as a wrong key: rows that exist are published as absent (plan
`2026-09-05-every-bounded-read-is-a-page-that-reads-as-a-corpus`, Layer 3).
So `require_collection` also reads the page's own disclosure of its bound,
the `BoundedReadMeta` keys beside the collection (`truncated`, `bound_kind`,
`next_cursor`, `total`, `enumerate_via`, `available`, `filter_narrowed`; the
wire contract is `qontinui-schemas/rust/src/page.rs`). A page is PARTIAL when
it is:

    truncated: true | truncated: null | bound_kind: at_least | bound_kind: unknown
    (or, on a door older than the contract, a non-null `next_cursor`)

A caller that means to read one ACKNOWLEDGES it: `acknowledge_truncation=True`
(CLI `--allow-truncated`, bash `envelope_collection --allow-truncated`). An
unacknowledged partial page still passes today; the refusal is turned on once
every caller that reads one on purpose says so. Acknowledge
only where a partial page is what you mean to read - a census that reports
`partial` itself, a newest-N view. To read the CORPUS, walk it:
`walk_collection(fetch, key, door)` (bash `envelope_walk`) follows
`next_cursor` to exhaustion and refuses a repeated cursor, a page cap, and a
last page that cannot show it is the last. `require_truncation(key)` (CLI
`--truncation`, bash `envelope_truncation`) returns the state itself.

`available: false` is refused ALWAYS - an unprovisioned store's empty page is
UNKNOWN, never zero, and acknowledging truncation does not make it a read.
A door that discloses NOTHING (no `truncated`, no `bound_kind`, no
`next_cursor`) reads `undisclosed`: it predates the contract, and
`require_collection` passes it as before, while `walk_collection` refuses it,
because a walk is a claim to have read everything.

# Server-side refusals this reader is the client half of

Phases 1-4 of the same plan make the servers refuse a wrong NAME on the way
in: coord's MCP dispatch answers an `isError` result naming the unknown
argument and the accepted set; coord's agent HTTP read doors answer `400
{"error", "unknown_params", "accepted_params"}` to an unknown query name;
qontinui-web bodies carry `extra="forbid"` and its query doors answer `422`
with the same `accepted_params` shape. Read a 400/422 of that shape as a
TYPO in the request, never as an outage.

# Provenance

Every value comes back with a `Provenance(door, source, fetched_at, mtime)`
so a verdict can say WHICH body it was read from and WHEN — the response-side
complement of the `/tmp` path-boundary plan
(`2026-09-02-msys-native-path-boundary-recurs-past-check-9-in-git-c`), whose
direction 5 names it. `mtime` is set when the body came from a file.

Stdlib only, no side effects at import, Python 3.9+.
"""

from __future__ import annotations

import argparse
import json
import sys
from dataclasses import dataclass
from datetime import datetime, timezone
from typing import Any, Callable, Optional, Sequence, Tuple

__all__ = [
    "Provenance",
    "EnvelopeUnknown",
    "Envelope",
    "load",
    "require_key",
    "require_collection",
    "require_truncation",
    "walk_collection",
    "require_first_present",
    "non_empty_str",
    "unwrap_mcp_text",
    "Truncation",
    "UNKNOWN_EXIT",
    "WALK_MAX_PAGES",
]

#: Exit status of the CLI (and of `envelope.sh`) on an UNKNOWN read. Not 1,
#: so a caller can tell "the key was absent" from "the reader crashed".
UNKNOWN_EXIT = 3

#: `BoundedReadMeta.bound_kind`'s closed vocabulary (qontinui-schemas `Bound`).
BOUND_KINDS = ("exact", "at_least", "complete", "unknown")

#: The page-disclosure keys `require_truncation` reads beside a collection,
#: in the order `Truncation.to_json` reports them.
_BOUND_KEYS = ("truncated", "bound_kind", "next_cursor", "total", "enumerate_via",
               "available", "filter_narrowed")

#: The default page cap of `walk_collection` (and `envelope_walk`). A walk
#: that reaches it is UNKNOWN, never "the corpus": a cursor that never ends is
#: a door defect, and an unbounded loop would hide it.
WALK_MAX_PAGES = 1000

def _now_iso() -> str:
    return datetime.now(timezone.utc).replace(microsecond=0).isoformat()


@dataclass(frozen=True)
class Provenance:
    """Where a value was read from: the door, the source (a URL, a path,
    `stdin`), when it was fetched, and the file mtime when the source is a
    file."""

    door: str
    source: str
    fetched_at: str
    mtime: Optional[str] = None

    def render(self) -> str:
        out = f"source={self.source} at {self.fetched_at}"
        if self.mtime:
            out += f" (mtime {self.mtime})"
        return out


class EnvelopeUnknown(Exception):
    """A read that could not be answered. Never `None`, never `[]`, never "".

    Carries the door, the dotted path that failed, the keys PRESENT at the
    level where it failed (so the author sees the wrong-key case at once),
    and the provenance of the body. `str()` is the `UNKNOWN:` line the CLI
    prints on stderr.

    `tool_text` is the tool's own error text, uncut, when the tool answered
    `isError` (None otherwise). `detail` keeps only its first 300 characters
    for display, which can end before the part a caller needs: coord sorts a
    refusal's keys, so a long `accepted_fields` precedes the `detail` naming
    the refused field.
    """

    def __init__(
        self,
        door: str,
        path: str,
        present_keys: Sequence[str],
        provenance: Provenance,
        detail: str = "",
        state: str = "absent",
        tool_text: Optional[str] = None,
    ) -> None:
        self.door = door
        self.state = state
        self.path = path
        self.present_keys = list(present_keys)
        self.provenance = provenance
        self.detail = detail
        self.tool_text = tool_text
        super().__init__(self.__str__())

    def __str__(self) -> str:
        present = ", ".join(self.present_keys)
        out = (
            f"UNKNOWN: {self.door}: key `{self.path}` {self.state}; "
            f"present: [{present}]; {self.provenance.render()}"
        )
        if self.detail:
            out += f"; {self.detail}"
        return out


def non_empty_str(value: Any) -> bool:
    """The `accept` predicate for the mint read: a string with at least one
    non-whitespace character. `" "` is not a token: accepted, it would become
    `Authorization: Bearer  ` and read downstream as a refused credential."""
    return isinstance(value, str) and value.strip() != ""


def _present_keys(container: Any) -> list:
    if isinstance(container, dict):
        return sorted(str(k) for k in container.keys())
    if isinstance(container, list):
        return [f"<list of {len(container)}>"]
    return [f"<{type(container).__name__}>"]


def _walk(payload: Any, path: str) -> Tuple[bool, Any, str, Any]:
    """Follow a dotted path. Returns (found, value, failing_prefix, container).

    A segment that is all digits indexes a list; `.` alone is the root.
    `found` is False at the
    FIRST level the path cannot continue; `container` is the value at that
    level, so the caller can name the keys present there.
    """
    if path in ("", "."):
        # `.` (or the empty path) is the ROOT: a door that answers a bare list
        # is read as `require_first_present(p, ("data", "."))`.
        return True, payload, "", payload
    cur = payload
    walked: list = []
    for seg in path.split("."):
        if isinstance(cur, dict) and seg in cur:
            cur = cur[seg]
        elif isinstance(cur, list) and seg.isdigit() and int(seg) < len(cur):
            cur = cur[int(seg)]
        else:
            return False, None, ".".join(walked), cur
        walked.append(seg)
    return True, cur, path, cur


def _prov(door: str, provenance: Optional[Provenance]) -> Provenance:
    if provenance is not None:
        return provenance
    return Provenance(door=door, source="<in-memory>", fetched_at=_now_iso())


def require_key(
    payload: Any,
    path: str,
    door: str,
    provenance: Optional[Provenance] = None,
) -> Tuple[Any, Provenance]:
    """The value at dotted `path`, or `EnvelopeUnknown` naming the keys
    present at the level where the path stopped resolving.

    Presence is what is tested — a key holding `null` is PRESENT and `None`
    is returned. Absence is the only UNKNOWN.
    """
    prov = _prov(door, provenance)
    found, value, prefix, container = _walk(payload, path)
    if not found:
        detail = f"stopped at `{prefix or '<root>'}`" if prefix != path else ""
        raise EnvelopeUnknown(door, path, _present_keys(container), prov, detail)
    return value, prov


@dataclass(frozen=True)
class Truncation:
    """What a page discloses about its own bound - the `BoundedReadMeta`
    keys beside its collection, classified.

    `state` is one of:

      * `complete`    - `truncated: false` (and `bound_kind` not `at_least` /
                        `unknown`), or a pre-contract door's `next_cursor: null`;
      * `truncated`   - `truncated: true`, `bound_kind: at_least`, or a
                        pre-contract door's non-null `next_cursor`: more rows
                        exist than this page holds;
      * `unknown`     - `truncated: null` or `bound_kind: unknown`: whether
                        more exist did not resolve, so it is not `complete`;
      * `undisclosed` - none of `truncated` / `bound_kind` / `next_cursor` is
                        present: a door that predates the contract.

    `truncated` / `bound_kind` / ... are the served values (None when the
    key is absent or null; `disclosed` names the keys that were present, so
    the two are told apart).
    """

    state: str
    truncated: Optional[bool]
    bound_kind: Optional[str]
    next_cursor: Optional[str]
    total: Optional[int]
    enumerate_via: Optional[str]
    available: Optional[bool]
    filter_narrowed: Any
    disclosed: Tuple[str, ...]

    @property
    def is_partial(self) -> bool:
        """True when this page cannot be the whole corpus (`truncated` or
        `unknown`). `undisclosed` is not partial - it is unread."""
        return self.state in ("truncated", "unknown")

    def to_json(self) -> dict:
        return {
            "state": self.state,
            "truncated": self.truncated,
            "bound_kind": self.bound_kind,
            "next_cursor": self.next_cursor,
            "total": self.total,
            "enumerate_via": self.enumerate_via,
            "available": self.available,
            "filter_narrowed": self.filter_narrowed,
            "disclosed": list(self.disclosed),
        }

    def render(self) -> str:
        cursor = "set" if self.next_cursor is not None else "null"
        return (f"state={self.state} truncated={json.dumps(self.truncated)} "
                f"bound_kind={self.bound_kind or 'null'} total={json.dumps(self.total)} "
                f"next_cursor={cursor} enumerate_via={self.enumerate_via or 'null'}")


def _parent_of(key: str) -> str:
    return key.rsplit(".", 1)[0] if "." in key else ""


def _sibling(parent: str, name: str) -> str:
    return f"{parent}.{name}" if parent else name


def require_truncation(
    payload: Any,
    key: str,
    door: str,
    provenance: Optional[Provenance] = None,
) -> Truncation:
    """The page's disclosure of its bound, read beside the collection `key`.

    A disclosure that is MALFORMED is `EnvelopeUnknown`, never a guess: a
    `truncated` that is not a bool or null, a `bound_kind` outside
    `BOUND_KINDS`, a `bound_kind` without `truncated` (a `BoundedReadMeta`
    carries every key), a `next_cursor` that is not a non-blank string or
    null, or a cursor beside a `truncated` that is not true (the contract's
    invariant: a cursor sits only on a truncated page). This reads the state;
    `require_collection` refuses only `available: false` of it today.
    """
    prov = _prov(door, provenance)
    parent_path = _parent_of(key)
    parent, _ = require_key(payload, parent_path or ".", door, prov)
    if not isinstance(parent, dict):
        raise EnvelopeUnknown(door, parent_path or "<root>", _present_keys(parent), prov,
                              f"the object holding `{key}` is a {type(parent).__name__}, not an object")
    present = _present_keys(parent)

    def bad(name: str, what: str) -> EnvelopeUnknown:
        return EnvelopeUnknown(door, _sibling(parent_path, name), present, prov,
                               f"the bound disclosure is malformed: {what}", state="is malformed")

    disclosed = tuple(k for k in _BOUND_KEYS if k in parent)
    truncated = parent.get("truncated")
    bound_kind = parent.get("bound_kind")
    next_cursor = parent.get("next_cursor")
    total = parent.get("total")
    enumerate_via = parent.get("enumerate_via")
    available = parent.get("available")
    if truncated is not None and not isinstance(truncated, bool):
        raise bad("truncated", f"{truncated!r} is not a bool or null")
    if bound_kind is not None and bound_kind not in BOUND_KINDS:
        raise bad("bound_kind", f"{bound_kind!r} is not one of {', '.join(BOUND_KINDS)}")
    if "bound_kind" in parent and "truncated" not in parent:
        raise bad("truncated", "absent beside `bound_kind` - a bounded-read page carries every key")
    # A cursor carrying a newline is refused here, not followed: the shell walker
    # keeps its seen-set one cursor per line, so both arms refuse it alike.
    if next_cursor is not None and not (isinstance(next_cursor, str) and next_cursor.strip() != ""
                                        and "\n" not in next_cursor and "\r" not in next_cursor):
        raise bad("next_cursor", f"{next_cursor!r} is not a non-blank single-line string or null")
    # An integral float (`5.0`) is an int here, as it is to the jq arm (`floor == .`).
    if total is not None and (isinstance(total, bool)
                              or not (isinstance(total, int)
                                      or (isinstance(total, float) and total.is_integer()))):
        raise bad("total", f"{total!r} is not an int or null")
    if enumerate_via is not None and not isinstance(enumerate_via, str):
        raise bad("enumerate_via", f"{enumerate_via!r} is not a string or null")
    if available is not None and not isinstance(available, bool):
        raise bad("available", f"{available!r} is not a bool or null")

    if "truncated" in parent:
        if next_cursor is not None and truncated is not True:
            raise bad("next_cursor", f"a cursor beside truncated={json.dumps(truncated)} - "
                                     "a cursor sits only on a truncated page")
        if truncated is True or bound_kind == "at_least":
            state = "truncated"
        elif truncated is None or bound_kind == "unknown":
            state = "unknown"
        else:
            state = "complete"
    elif "next_cursor" in parent:
        # A door older than the contract that pages by cursor: its cursor IS
        # its disclosure (`{records, next_cursor, count}`).
        state = "truncated" if next_cursor is not None else "complete"
    else:
        state = "undisclosed"
    return Truncation(state=state, truncated=truncated, bound_kind=bound_kind,
                      next_cursor=next_cursor, total=total, enumerate_via=enumerate_via,
                      available=available, filter_narrowed=parent.get("filter_narrowed"),
                      disclosed=disclosed)


def _refuse_partial(trunc: Truncation, key: str, door: str, prov: Provenance,
                    present: Sequence[str], acknowledge_truncation: bool) -> None:
    """Raise when a page may not be read as rows: `available: false`, always."""
    parent = _parent_of(key)
    if trunc.available is False:
        raise EnvelopeUnknown(door, _sibling(parent, "available"), present, prov,
                              "the store answered unavailable - an empty or short page here is "
                              "UNKNOWN, never zero; acknowledging truncation does not make it a read",
                              state="is false")
    # An unacknowledged partial page still passes: every caller that reads one on
    # purpose must acknowledge it before the refusal is turned on here.


def require_collection(
    payload: Any,
    key: str,
    door: str,
    provenance: Optional[Provenance] = None,
    count_key: str = "count",
    *,
    acknowledge_truncation: bool = False,
) -> Tuple[list, int, Provenance]:
    """The rows under `key` plus the sibling `count`, which must be present
    and equal to `len(rows)`. Both halves are UNKNOWN when absent: a page
    with no `count` came from a backend that predates the phase adding it,
    and that is not a zero.

    The page's bound (`require_truncation`) is read too: `available: false`
    is UNKNOWN. `acknowledge_truncation` records that a partial page is what
    the caller means to read; it changes no answer yet. Read the state with
    `require_truncation`; read the corpus with `walk_collection`.
    """
    prov = _prov(door, provenance)
    rows, _ = require_key(payload, key, door, prov)
    if not isinstance(rows, list):
        raise EnvelopeUnknown(
            door, key, _present_keys(rows), prov,
            f"`{key}` is a {type(rows).__name__}, not a list",
        )
    parent = key.rsplit(".", 1)[0] if "." in key else ""
    count_path = f"{parent}.{count_key}" if parent else count_key
    count, _ = require_key(payload, count_path, door, prov)
    if not isinstance(count, int) or isinstance(count, bool):
        raise EnvelopeUnknown(
            door, count_path, _present_keys(count), prov,
            f"`{count_path}` is a {type(count).__name__}, not an int",
        )
    if count != len(rows):
        raise EnvelopeUnknown(
            door, count_path, _present_keys(payload), prov,
            f"`{count_path}`={count} but `{key}` holds {len(rows)} row(s) — "
            f"the page is not self-consistent; do not act on either number",
        )
    trunc = require_truncation(payload, key, door, prov)
    _refuse_partial(trunc, key, door, prov, _present_keys(_walk(payload, parent or ".")[1]),
                    acknowledge_truncation)
    return rows, count, prov


def walk_collection(
    fetch: Callable[[Optional[str]], Any],
    key: str,
    door: str,
    *,
    count_key: str = "count",
    max_pages: int = WALK_MAX_PAGES,
    acknowledge_truncation: bool = False,
) -> Tuple[list, int, Truncation, Provenance]:
    """Read a corpus: every page, following `next_cursor` to exhaustion.

    `fetch(cursor)` returns one page - a parsed body or an `Envelope` (its
    provenance is kept) - for `cursor=None` first and then for each served
    `next_cursor`. Each page is read through `require_collection` (count
    checked, `available: false` refused). Returns `(rows, pages,
    last_page_truncation, last_provenance)`.

    UNKNOWN, never a short corpus: a cursor served twice (a loop), more than
    `max_pages` pages, and a LAST page - no cursor - that is not `complete`:
    a ranking (`enumerate_via` names the door that walks it), an `unknown`
    bound, or an `undisclosed` door, which cannot show its first page was its
    last. `acknowledge_truncation=True` accepts that last page as the end.
    """
    rows_all: list = []
    seen: set = set()
    cursor: Optional[str] = None
    prov = _prov(door, None)
    for page in range(1, max_pages + 1):
        got = fetch(cursor)
        if isinstance(got, Envelope):
            payload, prov = got.payload, got.provenance
        else:
            payload, prov = got, _prov(door, None)
        rows, _, _ = require_collection(payload, key, door, prov, count_key,
                                        acknowledge_truncation=True)
        trunc = require_truncation(payload, key, door, prov)
        rows_all.extend(rows)
        if trunc.state == "complete":
            return rows_all, page, trunc, prov
        if trunc.next_cursor is not None:
            if trunc.next_cursor in seen:
                raise EnvelopeUnknown(
                    door, _sibling(_parent_of(key), "next_cursor"), [f"page {page}"], prov,
                    "the door served a cursor it had already served - the walk would loop; "
                    f"{len(rows_all)} row(s) read so far are not the corpus", state="repeats")
            seen.add(trunc.next_cursor)
            cursor = trunc.next_cursor
            continue
        if acknowledge_truncation:
            return rows_all, page, trunc, prov
        if trunc.state == "undisclosed":
            why = "the door discloses no bound and serves no cursor, so its last page cannot be shown to be the last"
        elif trunc.enumerate_via:
            why = f"a ranking with no cursor - enumerate the corpus through `{trunc.enumerate_via}`"
        else:
            why = f"the last page is {trunc.state} with no cursor to continue"
        raise EnvelopeUnknown(door, key, [f"page {page}"], prov,
                              f"{why} ({trunc.render()}); {len(rows_all)} row(s) read are not the corpus",
                              state="walk did not reach the end")
    raise EnvelopeUnknown(door, key, [f"{max_pages} pages"], prov,
                          f"the walk reached its {max_pages}-page cap with a cursor still served; "
                          f"{len(rows_all)} row(s) read are not the corpus", state="walk exceeded its page cap")


def require_first_present(
    payload: Any,
    paths: Sequence[str],
    door: str,
    *,
    accept: Optional[Callable[[Any], bool]] = None,
    provenance: Optional[Provenance] = None,
) -> Tuple[Any, str, Provenance]:
    """The first of `paths` that is present AND (when `accept` is given)
    whose value satisfies it. Returns `(value, path_used, provenance)`.

    Raises naming every path tried and, for each, whether it was absent or
    rejected. This is the mint read: `data` is present in EVERY shape the
    runner answers (as an object in two of them), so a plain first-present
    walk would always hand back the object — the predicate is what makes
    the tuple order mean something.
    """
    prov = _prov(door, provenance)
    if not paths:
        raise EnvelopeUnknown(door, "<no paths>", _present_keys(payload), prov,
                              "require_first_present called with no paths")
    tried: list = []
    for path in paths:
        found, value, prefix, container = _walk(payload, path)
        if not found:
            tried.append(f"`{path}` absent (present at `{prefix or '<root>'}`: "
                         f"[{', '.join(_present_keys(container))}])")
            continue
        if accept is not None and not accept(value):
            tried.append(f"`{path}` rejected ({type(value).__name__})")
            continue
        return value, path, prov
    raise EnvelopeUnknown(
        door, " | ".join(paths), _present_keys(payload), prov,
        "tried: " + "; ".join(tried),
    )


def unwrap_mcp_text(
    payload: Any,
    door: str,
    provenance: Optional[Provenance] = None,
) -> Any:
    """The tool's own body out of an MCP `tools/call` result.

    `coord-revive.sh call` prints the MCP `result` object, whose body is a
    JSON STRING at `content[0].text` - so `hits` is one decode deeper than any
    `require_*` reaches, and reading it straight off the result answers
    "absent" every time. The unwrap:

      * a full JSON-RPC envelope (`jsonrpc` present) descends into `result`;
        an `error` there is UNKNOWN naming it;
      * an `isError` that is present and not falsy (`true`, `"true"`, `1`, any
        non-empty value other than `false`/`"false"`/`0`/`null`) is UNKNOWN
        naming the tool's own error text - an error result is never a body
        with zero rows;
      * `content` present: it must hold EXACTLY ONE item, whose `text` is a
        string holding JSON, else UNKNOWN naming which half failed. A second
        item is refused rather than ignored: coord answers one text item, and
        a body spread over two is not one this reader can vouch for;
      * ...with ONE exception, the runner's own tenant notice. The coord-mcp
        proxy's tenant check (qontinui-runner `coord_mcp_tenant.rs`, plan
        2026-09-20-a-sessions-tenant-follows-its-repo-and-every-coord-answer-names-its-tenant)
        appends one text item after coord's body, the same text it also
        writes into `structuredContent` as `io.qontinui/tenant_notice`. It is
        read off that ITEM, so exactly two items are required and the second
        must open with the notice's own prefix:
          - `TENANT UNVERIFIED:` the item is dropped and item 0 is read exactly
            as a one-item result is, so a list body stays a list. The proxy
            appends this notice only on a nonce's first call and on identity
            tools (`coord_orient` among them), so most answers in such a
            session already carry none; before this the `/finish-session`
            step 1a ownership read of `coord_orient` was UNKNOWN on every
            such box (measured 2026-11-11 through the proxy);
          - `TENANT MISMATCH:` UNKNOWN, quoting the notice. The runner labels
            the answer another project's data, and this reader refused it
            before this rule existed and still does;
          - any other second item, or a third, keeps the refusal above;
      * no `content` at all: the object itself falls through unchanged (a
        body that was never wrapped), so a later `require_*` still names the
        key it could not find.
    """
    prov = _prov(door, provenance)
    cur = payload
    if isinstance(cur, dict) and "jsonrpc" in cur:
        if "error" in cur:
            raise EnvelopeUnknown(door, "error", _present_keys(cur), prov,
                                  f"the JSON-RPC call failed: {json.dumps(cur['error'])[:300]}",
                                  state="present")
        cur, _ = require_key(cur, "result", door, prov)
    if not isinstance(cur, dict):
        return cur
    if "isError" in cur and cur["isError"] not in (False, None, 0, "", "false", "False"):
        text = ""
        content = cur.get("content")
        if isinstance(content, list) and content and isinstance(content[0], dict):
            text = str(content[0].get("text", ""))
        raise EnvelopeUnknown(door, "isError", _present_keys(cur), prov,
                              f"the tool answered an error, not a body: {text[:300]!r}",
                              state="is true", tool_text=text)
    if "content" not in cur:
        return cur
    content = cur["content"]
    if (isinstance(content, list) and len(content) == 2 and isinstance(content[1], dict)
            and isinstance(content[1].get("text"), str)):
        notice = content[1]["text"]
        if notice.startswith("TENANT MISMATCH:"):
            raise EnvelopeUnknown(door, "content.1.text", _present_keys(cur), prov,
                                  "the runner's tenant check names this answer another project's data: "
                                  f"{notice[:300]!r}", state="is a TENANT MISMATCH notice")
        if notice.startswith("TENANT UNVERIFIED:"):
            cur = dict(cur, content=content[:1])
            content = cur["content"]
    if isinstance(content, list) and len(content) > 1:
        raise EnvelopeUnknown(door, "content", _present_keys(cur), prov,
                              f"an MCP result carrying {len(content)} content items; exactly one is read",
                              state="holds more than one item")
    found, text, prefix, container = _walk(cur, "content.0.text")
    if not found or not isinstance(text, str):
        raise EnvelopeUnknown(door, "content.0.text", _present_keys(container), prov,
                              "an MCP result whose `content[0].text` is absent or not a string",
                              state="absent or not a string")
    try:
        return json.loads(text)
    except ValueError as exc:
        raise EnvelopeUnknown(door, "content.0.text", _present_keys(cur), prov,
                              f"`content[0].text` is not JSON ({exc.__class__.__name__}); "
                              f"first 120 chars: {text[:120]!r}", state="not JSON") from None


@dataclass(frozen=True)
class Envelope:
    """A parsed body plus its provenance; the method forms forward to the
    module functions with `door` and `provenance` filled in."""

    payload: Any
    provenance: Provenance

    @property
    def door(self) -> str:
        return self.provenance.door

    def mcp_body(self) -> "Envelope":
        """This envelope with the MCP `result` wrapper removed (`unwrap_mcp_text`)."""
        return Envelope(payload=unwrap_mcp_text(self.payload, self.door, self.provenance),
                        provenance=self.provenance)

    def require_key(self, path: str) -> Tuple[Any, Provenance]:
        return require_key(self.payload, path, self.door, self.provenance)

    def require_collection(
        self, key: str, count_key: str = "count", *, acknowledge_truncation: bool = False,
    ) -> Tuple[list, int, Provenance]:
        return require_collection(self.payload, key, self.door, self.provenance, count_key=count_key,
                                  acknowledge_truncation=acknowledge_truncation)

    def require_truncation(self, key: str) -> Truncation:
        return require_truncation(self.payload, key, self.door, self.provenance)

    def require_first_present(
        self,
        paths: Sequence[str],
        *,
        accept: Optional[Callable[[Any], bool]] = None,
    ) -> Tuple[Any, str, Provenance]:
        return require_first_present(self.payload, paths, self.door,
                                     accept=accept, provenance=self.provenance)


def load(
    text_or_bytes: Any,
    *,
    door: str,
    source: str,
    mtime: Optional[str] = None,
) -> Envelope:
    """Parse a body. Unparseable JSON is an `EnvelopeUnknown` naming the
    first 120 bytes — never an empty dict, which would let every later read
    fail as "absent" against a body that was never JSON at all."""
    prov = Provenance(door=door, source=source, fetched_at=_now_iso(), mtime=mtime)
    if isinstance(text_or_bytes, (bytes, bytearray)):
        raw = bytes(text_or_bytes)
        text = raw.decode("utf-8", errors="replace")
    else:
        text = str(text_or_bytes)
        raw = text.encode("utf-8", errors="replace")
    try:
        payload = json.loads(text)
    except ValueError as exc:
        head = raw[:120].decode("utf-8", errors="replace")
        raise EnvelopeUnknown(
            door, "<json>", [], prov,
            f"body is not JSON ({exc.__class__.__name__}: {exc}); first 120 bytes: {head!r}",
        ) from None
    return Envelope(payload=payload, provenance=prov)


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------

_ACCEPTS = {
    "any": None,
    "non-empty-str": non_empty_str,
}


def _concat_pages(raw: bytes) -> int:
    """The bash walk's join: one JSON array per line in, one array out. A line
    that is not an array is UNKNOWN (exit 3, nothing on stdout) - a page the
    walk could not read must not shorten the corpus it prints. Lines split on
    `\\n` only: compact JSON escapes every newline inside a string, while
    `str.splitlines` would also split on U+2028 left raw inside one."""
    rows: list = []
    for n, line in enumerate(raw.decode("utf-8", errors="replace").split("\n"), 1):
        if not line.strip():
            continue
        try:
            page = json.loads(line)
        except ValueError:
            page = None
        if not isinstance(page, list):
            sys.stderr.write(f"UNKNOWN: concat-pages: line {n} is not a JSON array; nothing on stdout\n")
            return UNKNOWN_EXIT
        rows.extend(page)
    sys.stdout.buffer.write(json.dumps(rows, ensure_ascii=False, separators=(",", ":")).encode("utf-8"))
    sys.stdout.buffer.write(b"\n")
    sys.stdout.flush()
    return 0


def _cli(argv: Sequence[str]) -> int:
    parser = argparse.ArgumentParser(
        prog="envelope.py",
        description="Typed envelope reads. Prints the value as JSON on stdout (exit 0); "
                    "on an UNKNOWN read prints NOTHING on stdout, an `UNKNOWN:` line on "
                    f"stderr, and exits {UNKNOWN_EXIT}.",
    )
    sub = parser.add_subparsers(dest="verb", required=True)
    req = sub.add_parser("require", help="read one key, the first of several, or a counted collection")
    req.add_argument("--door", required=True, help="the door the body came from (named in the UNKNOWN line)")
    req.add_argument("--source", default="stdin", help="provenance source label (default: stdin)")
    how = req.add_mutually_exclusive_group(required=True)
    how.add_argument("--key", help="dotted path, e.g. data.value (`.` is the whole body)")
    how.add_argument("--first-of", help="comma-separated dotted paths tried in order")
    how.add_argument("--collection", help="collection key whose sibling `count` must equal len(rows)")
    how.add_argument("--truncation", help="collection key whose page-bound disclosure to print as JSON "
                                          "({state, truncated, bound_kind, next_cursor, ...})")
    req.add_argument("--accept", choices=sorted(_ACCEPTS), default="any",
                     help="predicate a --first-of value must satisfy (non-empty-str for the mint read)")
    req.add_argument("--count-key", default="count", help="sibling count key for --collection (default: count)")
    req.add_argument("--allow-truncated", action="store_true",
                     help="--collection: ACKNOWLEDGE that a partial page is what you mean to read "
                          "(`available: false` is still UNKNOWN)")
    sub.add_parser("concat-pages", help="stdin: one JSON array per line (the walk's pages); stdout: one array")
    req.add_argument("--mcp-text", action="store_true",
                     help="the body is an MCP tools/call result (coord-revive.sh call stdout): decode "
                          "content[0].text first; isError or a non-JSON text is UNKNOWN")
    req.add_argument("--raw", action="store_true",
                     help="print a string value bare (jq -r); non-strings are still JSON")
    args = parser.parse_args(list(argv))

    raw = sys.stdin.buffer.read()
    if args.verb == "concat-pages":
        return _concat_pages(raw)
    try:
        env = load(raw, door=args.door, source=args.source)
        if args.mcp_text:
            env = env.mcp_body()
        if args.key is not None:
            value, _ = env.require_key(args.key)
        elif args.first_of is not None:
            paths = tuple(p for p in args.first_of.split(",") if p != "")
            value, _, _ = env.require_first_present(paths, accept=_ACCEPTS[args.accept])
        elif args.truncation is not None:
            value = env.require_truncation(args.truncation).to_json()
        else:
            value, _, _ = env.require_collection(args.collection, count_key=args.count_key,
                                                 acknowledge_truncation=args.allow_truncated)
    except EnvelopeUnknown as exc:
        sys.stderr.write(str(exc) + "\n")
        sys.stderr.flush()
        return UNKNOWN_EXIT

    if args.raw and isinstance(value, str):
        out = value
    else:
        out = json.dumps(value, ensure_ascii=False, separators=(",", ":"))
    sys.stdout.buffer.write(out.encode("utf-8"))
    sys.stdout.buffer.write(b"\n")
    sys.stdout.flush()
    return 0


if __name__ == "__main__":
    sys.exit(_cli(sys.argv[1:]))
