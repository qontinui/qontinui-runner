#!/usr/bin/env python3
"""What the runner on this computer says about finished sessions.

Two reads, both GET, both on the loopback:

  closing()       /sessions/closing: every finished session whose tab is still
                  open, what holds it, and whether this computer closes tabs
  finish_check()  /sessions/<claude session id>/finish-check: what one session
                  still has open, judged as the runner judges a finish report

Each returns an `Answer`. Look at its `state` before its `value`:

  answered    the runner said it
  older       this runner has no such route (404 or 405)
  not_hosted  finish_check() only: this runner does not run that session
  unread      everything else: no connection, a time-out, an error status, a
              body of another shape

`unread` is never "nothing is open", and `older` is never "nothing answers". A
field that an answer leaves out reads as None, and None means "not told": never
zero, never "none".

    python3 -I lib/runner_closing.py finish-check <claude session id> [--port N]

prints lines of fields separated by tabs, `-` for a field that was not told.
First `answered`, what the runner would say to a finish report now (accept,
refuse, record_waiting_human), and in_turn or between_turns; or another state,
and why. Then one line per open thing: kind, open or unread, tree, what it is,
what to do. Exit 0 answered, 3 unread, 4 older or not hosted.

Standard library and envelope.py beside this file only: the command-scripts
skill carries both to computers that have nothing else of this repository.
"""

from __future__ import annotations

import http.client
import json
import os
import re
import sys
import urllib.error
import urllib.request
from dataclasses import dataclass
from typing import Any, Optional

# A provisioned skill directory must not collect a __pycache__.
sys.dont_write_bytecode = True
_here = os.path.dirname(os.path.abspath(__file__))
if _here not in sys.path:
    sys.path.insert(0, _here)
from envelope import EnvelopeUnknown, load  # noqa: E402

ANSWERED, OLDER, NOT_HOSTED, UNREAD = "answered", "older", "not_hosted", "unread"

#: The runner answers a route it does not have with one of these.
NO_ROUTE = (404, 405)

UUID = re.compile(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}", re.I)

#: What holds a finished tab open, in the words of the page /admin/coord/unfinished.
WORDS = {
    "background_work": "a command, an agent or a monitor is still running",
    "dialog_open": "a dialog is open in the tab",
    "unsent_text": "there is unsent text in the tab",
    "wake_up_pending": "it has set itself a wake-up",
    "person_present": "somebody typed in this tab, or had it in front, within the last hour",
    "repeating_schedule": "it runs a repeating job",
    "first_ci_result": "its pull request has no first CI result yet",
    "own_unsaved_work": "work in its own worktree that exists only there",
    "finish_taken_back": "it went on working after it reported finished",
    "activity_unreadable": "the runner cannot tell whether it is working",
    "exit_refused": "it could not be asked to exit",
    "exit_stuck": "it did not exit when asked",
    "coord_unreadable": "the runner has lost contact with coord",
    "coord_not_finished": "coord has not taken its finish",
    "closing_off": "closing is switched off on this computer",
    "closing_paused": "closing is paused on this computer",
    "overlord_exempt": "its user has pressed Hands off for it",
    "overlord_exemption_unreadable": "the runner cannot read whether its user has pressed Hands off for it",
}

#: What else a false close can have left open (`closing.pausedBy.reasons`). It holds no tab.
LEFT_BEHIND = {"operator_question_open": "it waits for the operator's answer"}

#: Who switched closing off (`closing.source`, or the part of `closing_off:<…>`).
OFF_BY = {
    "setting": "by the saved setting",
    "machine_switch": "by this computer's own switch",
    "settings_unreadable": "because the runner's settings file cannot be read",
}


def base(word: str) -> str:
    """`closing_off:setting` -> `closing_off`: readers match the part before the colon."""
    return word.split(":", 1)[0]


def say(word: str) -> str:
    """The word in plain English. One this reader does not know is shown as it is."""
    text = WORDS.get(base(word)) or LEFT_BEHIND.get(word)
    if text is None:
        return word
    source = OFF_BY.get(word.partition(":")[2])
    return f"{text} {source}" if source else text


@dataclass(frozen=True)
class Answer:
    state: str
    value: Any = None  # a FinishedList or a FinishCheck when `answered`, else None
    why: str = ""  # one line, empty when `answered`


@dataclass(frozen=True)
class Closing:
    """Whether this computer closes tabs by itself."""

    state: Optional[str]  # on | shadow | off | paused
    source: Optional[str]
    since: Optional[int]
    false_closes: tuple  # (Claude session id, reasons) of each close that left work behind

    @property
    def memory_lost(self) -> bool:
        """The runner could not read what it knew of its finished sessions."""
        return self.state == "paused" and self.source == "memory_unreadable"


@dataclass(frozen=True)
class Session:
    """One finished session whose tab is still open. Times are epoch milliseconds."""

    terminal_id: Optional[str]
    claude_id: Optional[str]
    coord_id: Optional[str]
    name: Optional[str]
    account: Optional[str]
    page: Optional[str]
    page_name: Optional[str]  # what the window calls the page
    finished_at: Optional[int]
    decision: Optional[str]  # wait | list | close | elsewhere
    row: Optional[int]
    reason: Optional[str]
    reasons: Optional[tuple]  # None: not told. (): nothing holds it
    since: Optional[int]
    closes_at: Optional[int]
    detail: Optional[str]

    def held_by(self) -> Optional[frozenset]:
        """The reasons without their sources, or None when they were not told."""
        if self.reasons is None:
            return None
        return frozenset(base(r) for r in self.reasons)

    @property
    def kept(self) -> bool:
        """Its user keeps it from the product (Hands off), so only a person ends it."""
        return self.reason == "overlord_exempt"


@dataclass(frozen=True)
class HandsOff:
    """A tab whose user keeps its session from the product, finished or not."""

    terminal_id: Optional[str]
    claude_id: Optional[str]
    known: bool  # False: the runner could not read whether its user does


@dataclass(frozen=True)
class FinishedList:
    device_id: Optional[str]
    hostname: Optional[str]
    build_id: Optional[str]
    read_at: Optional[int]
    pass_told: bool  # False: the answer does not say. True with pass_at None: no pass yet
    pass_at: Optional[int]
    closing: Closing
    coord_readable: Optional[bool]
    finished_open: Optional[int]
    over_three_hours: Optional[int]
    over_a_day: Optional[int]
    sessions: tuple
    hands_off: tuple = ()

    def keeps(self, claude_id: Optional[str] = None, terminal_id: Optional[str] = None) -> Optional[str]:
        """Why the product leaves this session alone on its user's word, or None.
        One whose word could not be read is left alone too. The rows of `sessions`
        cannot answer this: a session that has not finished has none."""
        for one in self.hands_off:
            same_session = claude_id and (one.claude_id or "").lower() == claude_id.lower()
            if same_session or (terminal_id and one.terminal_id == terminal_id):
                return say("overlord_exempt" if one.known else "overlord_exemption_unreadable")
        return None


@dataclass(frozen=True)
class OpenThing:
    """One thing a session still has open."""

    kind: str
    state: str  # open | unread; a word this reader does not know reads as unread
    what: Optional[str]
    do: Optional[str]
    tree: Optional[str]


@dataclass(frozen=True)
class FinishCheck:
    claude_id: Optional[str]
    in_turn: Optional[bool]
    finished: Optional[bool]
    would: Optional[str]  # accept | refuse | record_waiting_human
    open: tuple


# ------------------------------------------------------------------ the request

class NoAnswer(Exception):
    """The runner gave no HTTP answer: refused, timed out, or cut off."""


def base_url(port=None) -> str:
    # 127.0.0.1, never the name: the runner binds IPv4 only, and Windows tries
    # ::1 first, which costs two seconds per call.
    return f"http://127.0.0.1:{port or os.environ.get('QONTINUI_RUNNER_API_PORT') or 9876}"


#: No proxy: a proxy named in the environment cannot reach this loopback.
_opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def http_call(method: str, path: str, body: Optional[dict] = None, port=None, timeout: float = 20):
    """(status, body text) of one request to the runner, or NoAnswer."""
    data = None if body is None else json.dumps(body).encode("utf-8")
    request = urllib.request.Request(base_url(port) + path, data=data, method=method)
    if data is not None:
        request.add_header("Content-Type", "application/json")
    try:
        try:
            with _opener.open(request, timeout=timeout) as reply:
                return reply.status, reply.read().decode("utf-8", errors="replace")
        except urllib.error.HTTPError as reply:
            with reply:
                return reply.code, reply.read().decode("utf-8", errors="replace")
    except (OSError, http.client.HTTPException) as e:
        raise NoAnswer(f"{method} {path}: {type(e).__name__}: {e}") from None


def error_text(text: str) -> Optional[str]:
    """The `error` of a refusal's body, or None when the body carries none."""
    try:
        error, _ = load(text, door="runner refusal", source="runner").require_key("error")
    except EnvelopeUnknown:
        return None
    return _text(error)


def _get(path: str, port, timeout: float, parse) -> Answer:
    door = f"GET {path}"
    try:
        status, text = http_call("GET", path, port=port, timeout=timeout)
    except NoAnswer as e:
        return Answer(UNREAD, why=str(e))
    if status in NO_ROUTE:
        if error_text(text) == NOT_HOSTED:
            return Answer(NOT_HOSTED, why=f"{door}: this runner does not host the session")
        return Answer(OLDER, why=f"{door}: this runner has no such route (HTTP {status})")
    if status != 200:
        return Answer(UNREAD, why=f"{door}: HTTP {status}: {error_text(text) or 'no reason given'}")
    try:
        envelope = load(text, door=door, source=base_url(port) + path)
        success, _ = envelope.require_key("success")
        if success is not True:
            return Answer(UNREAD, why=f"{door}: {error_text(text) or 'success is not true'}")
        data, _ = envelope.require_key("data")
        return Answer(ANSWERED, value=parse(data))
    except (EnvelopeUnknown, _Shape) as e:
        return Answer(UNREAD, why=f"{door}: {e}")


# ------------------------------------------------------------------- the shapes

class _Shape(Exception):
    """The answer is not the agreed shape."""


#: Everything that could start a new line or a terminal sequence.
CONTROL = re.compile(r"[\x00-\x1f\x7f-\x9f\u2028\u2029]+")


def _text(value: Any) -> Optional[str]:
    """One line of text. A session's name and the detail are other sessions' words."""
    if isinstance(value, int) and not isinstance(value, bool):
        return str(value)
    return (CONTROL.sub(" ", value).strip() or None) if isinstance(value, str) else None


def _number(value: Any) -> Optional[int]:
    return value if isinstance(value, int) and not isinstance(value, bool) and value >= 0 else None


def _yes_no(value: Any) -> Optional[bool]:
    return value if isinstance(value, bool) else None


def _object(value: Any) -> dict:
    return value if isinstance(value, dict) else {}


def _words(value: Any) -> Optional[tuple]:
    if not isinstance(value, list):
        return None
    return tuple(_text(w) or "?" for w in value)


def _rows(data: Any, key: str) -> list:
    rows = _object(data).get(key)
    if not isinstance(rows, list):
        raise _Shape(f"the answer has no list `{key}`")
    if not all(isinstance(r, dict) for r in rows):
        raise _Shape(f"an entry of `{key}` is not an object")
    return rows


def _session(r: dict) -> Session:
    return Session(
        terminal_id=_text(r.get("terminalId")),
        claude_id=_text(r.get("claudeSessionId")),
        coord_id=_text(r.get("coordSessionId")),
        name=_text(r.get("name")),
        account=_text(r.get("account")),
        page=_text(r.get("page")),
        page_name=_text(r.get("pageName")),
        finished_at=_number(r.get("finishedAt")),
        decision=_text(r.get("decision")),
        row=_number(r.get("row")),
        reason=_text(r.get("reason")),
        reasons=_words(r.get("reasons")),
        since=_number(r.get("since")),
        closes_at=_number(r.get("closesAt")),
        detail=_text(r.get("detail")),
    )


def _hands_off(data: Any) -> tuple:
    """A runner without the button does not send the list."""
    if _object(data).get("handsOff") is None:
        return ()
    return tuple(HandsOff(terminal_id=_text(r.get("terminalId")), claude_id=_text(r.get("claudeSessionId")),
                          known=r.get("known") is True) for r in _rows(data, "handsOff"))


def parse_closing(data: Any) -> FinishedList:
    rows = _rows(data, "sessions")
    computer, closing, counts = (_object(data.get(k)) for k in ("computer", "closing", "counts"))
    # A runner that names only the first one says it in `pausedBy`.
    closes = closing.get("falseCloses")
    closes = closes if isinstance(closes, list) else [closing.get("pausedBy")]
    return FinishedList(
        device_id=_text(computer.get("deviceId")),
        hostname=_text(computer.get("hostname")),
        build_id=_text(computer.get("buildId")),
        read_at=_number(data.get("readAt")),
        pass_told="passAt" in data,
        pass_at=_number(data.get("passAt")),
        closing=Closing(
            state=_text(closing.get("state")),
            source=_text(closing.get("source")),
            since=_number(closing.get("since")),
            false_closes=tuple((_text(c.get("claudeSessionId")), _words(c.get("reasons")) or ())
                               for c in closes if isinstance(c, dict)),
        ),
        coord_readable=_yes_no(data.get("coordReadable")),
        finished_open=_number(counts.get("finishedOpen")),
        over_three_hours=_number(counts.get("overThreeHours")),
        over_a_day=_number(counts.get("overADay")),
        sessions=tuple(_session(r) for r in rows),
        hands_off=_hands_off(data),
    )


def parse_finish_check(data: Any) -> FinishCheck:
    rows = _rows(data, "open")
    return FinishCheck(
        claude_id=_text(data.get("claudeSessionId")),
        in_turn=_yes_no(data.get("inTurn")),
        finished=_yes_no(data.get("finished")),
        would=_text(data.get("would")),
        open=tuple(
            OpenThing(
                kind=_text(r.get("kind")) or "not told",
                state="open" if r.get("state") == "open" else UNREAD,
                what=_text(r.get("what")),
                do=_text(r.get("do")),
                tree=_text(r.get("tree")),
            )
            for r in rows
        ),
    )


def closing(port=None, timeout: float = 20) -> Answer:
    """GET /sessions/closing."""
    return _get("/sessions/closing", port, timeout, parse_closing)


def finish_check(claude_id: str, port=None, timeout: float = 20) -> Answer:
    """GET /sessions/<claude session id>/finish-check."""
    if not UUID.fullmatch(claude_id):
        return Answer(UNREAD, why=f"not a Claude session id: {claude_id!r}")
    return _get(f"/sessions/{claude_id}/finish-check", port, timeout, parse_finish_check)


# ------------------------------------------------------------------ for a shell

def main(argv: list) -> int:
    import argparse

    ap = argparse.ArgumentParser(prog="runner_closing.py")
    ap.add_argument("what", choices=["finish-check"])
    ap.add_argument("claude_id")
    ap.add_argument("--port")
    ap.add_argument("--timeout", type=float, default=20)
    a = ap.parse_args(argv)
    answer = finish_check(a.claude_id, port=a.port, timeout=a.timeout)
    lines = [[answer.state, answer.why]]
    if answer.state == ANSWERED:
        check = answer.value
        lines = [[answer.state, check.would, {True: "in_turn", False: "between_turns"}.get(check.in_turn)]]
        lines += [[t.kind, t.state, t.tree, t.what, t.do] for t in check.open]
    text = "".join("\t".join(_text(field) or "-" for field in line) + "\n" for line in lines)
    sys.stdout.buffer.write(text.encode("utf-8"))  # bytes, so Windows adds no CR
    return {ANSWERED: 0, UNREAD: 3}.get(answer.state, 4)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
