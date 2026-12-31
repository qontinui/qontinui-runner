#!/usr/bin/env python3
"""The finished sessions on this computer whose tabs are still open.

    runner-closing.py                 list them, and what holds each one
    runner-closing.py --close         ask the runner to close them, tab by tab
    runner-closing.py --anyway WHICH  end this one tab whatever holds it

    --only PREFIX[,PREFIX]  only these terminals
    --tab NAME              only the sessions in this tab of the window (repeatable)
    --port N                the runner's port (default $QONTINUI_RUNNER_API_PORT or 9876)
    --rows-out FILE         append one JSON line per tab asked for (triage-sessions.py's record)

The runner decides and this script has no rule of its own: it shows the answer
of GET /sessions/closing. With --close it sends POST /terminals/<id>/graceful-exit
for each tab that the runner would close, or holds without waiting for anything.
The runner judges the tab again at that moment, also while closing is off or
paused there, and refuses what is still held. Each tab is then looked up in the
runner's own list of tabs. The tab this script runs in is never asked for.

--anyway is a person's order about one session. WHICH is its name, or its
terminal or Claude session id (eight characters are enough).

Exit codes:
  0  done: listed, or every tab that was asked for is gone
  1  at least one of them is still open or still runs without its tab, or
     nobody could tell
  2  usage
  3  the runner's list could not be read, which is not "none", or the runner
     counts finished sessions and has not listed them yet
  4  this runner is older than the new closer and has no such list
  5  --only or --tab means none of the finished sessions here
The last line says the same in words, also when the script is interrupted.
"""

from __future__ import annotations

import argparse
import json
import os
import signal
import sys
import time
from datetime import datetime
from typing import Optional
from urllib.parse import quote

# A provisioned skill directory must not collect a __pycache__.
sys.dont_write_bytecode = True
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "lib"))
import runner_closing as rc  # noqa: E402
from envelope import EnvelopeUnknown, load  # noqa: E402

DONE, STILL_OPEN, USAGE, UNREAD, OLDER, NONE_MEANT = 0, 1, 2, 3, 4, 5

#: The runner may wait 30 s for a pass that is running, and 60 s for `/exit`.
EXIT_ANSWER_WITHIN = 150
#: How often, and how far apart, a closed tab is looked up.
READ_BACK_WITHIN, READ_BACK_EVERY = 10, 0.5
#: What one read of the list of tabs gets at least, however late it begins.
READ_BACK_ONE = 5


class Interrupted(BaseException):
    """TERM, INT or HUP. Not an Exception, so no handler below swallows it."""


#: What an interruption has to report: which request may still be acted on.
in_flight = ""

#: What the runner can answer about one tab, beside the words of its list.
ANSWER_WORDS = {
    "not_finished": "its session has not reported finished",
    "no_session": "no session runs in it",
    "other_computer": "its session runs on another computer",
    "elsewhere": "this runner's closer does not decide about it",
    "starting": "the runner is still starting",
    "records_unreadable": "the runner could not read its own records",
    "session_changed": "its session has worked again since it was listed, or another one runs in it by now",
}

#: What it can answer about a tab that is gone, when that is not the whole of it:
#: this script's outcome, and what it says.
OUTLIVED = {
    "lives_on": ("running", "its tab is gone, and its Claude Code still runs"),
    "process_unread": ("unknown", "its tab is gone; whether its Claude Code still runs could not be read"),
}


# ---------------------------------------------------------------------- in words

def clock(ms: Optional[int]) -> str:
    """Local time of day, with the date when it is not today."""
    if ms is None:
        return "an unknown time"
    try:
        at = datetime.fromtimestamp(ms / 1000)
    except (OverflowError, OSError, ValueError):
        return f"an unreadable time ({ms})"
    return at.strftime("%H:%M" if at.date() == datetime.now().date() else "%Y-%m-%d %H:%M")


def who(s: rc.Session) -> str:
    name = s.name or f"(no name, Claude session {(s.claude_id or 'unknown')[:8]})"
    return (f"{name} [account {s.account or 'unknown'}, tab {s.page_name or s.page or 'unknown'}, "
            f"terminal {(s.terminal_id or 'unknown')[:8]}]")


def words(reason: str) -> str:
    said = ANSWER_WORDS.get(reason) or rc.say(reason)
    return said if said == reason else f"{said} ({reason})"


def why(s: rc.Session) -> str:
    """What the runner does with this tab, and what holds it."""
    closes = f"closes at {clock(s.closes_at)}" if s.closes_at is not None else ""
    if s.decision == "close":
        return closes or "closes in the next pass"
    if s.kept:
        return f"left alone: {words(s.reason)}"
    if s.decision == "elsewhere":
        return "not decided by this runner's closer"
    if s.decision not in ("wait", "list"):
        return f"the runner's decision reads {s.decision!r}, which this script does not know"
    if s.reason is None:
        return f"{closes} if it stays quiet" if closes else "waits; the runner does not say for what"
    held = "waits" if s.decision == "wait" else "held open"
    since = f" since {clock(s.since)}" if s.since is not None else ""
    return f"{held}{since}: {words(s.reason)}" + (f"; {closes} if nothing changes" if closes else "")


def print_session(s: rc.Session) -> None:
    print(f"  {who(s)}")
    print(f"      finished {clock(s.finished_at)}; {why(s)}")
    if s.detail:
        print(f"      {s.detail}")
    others = [words(r) for r in s.reasons or () if r != s.reason]
    if others:
        print(f"      also: {'; '.join(others)}")


def closing_words(c: rc.Closing) -> str:
    since = f" since {clock(c.since)}" if c.since is not None else ""
    if c.state == "on":
        return "works"
    if c.state == "shadow":
        return f"every tab is judged and none is closed{since} (state `shadow`)"
    if c.state == "off":
        return f"switched off{since} {rc.OFF_BY.get(c.source or '', f'(source {c.source!r})')}"
    if c.state == "paused":
        why = ["the runner could not read what it knew of its finished sessions"] if c.memory_lost else []
        why += [f"session {session or 'unknown'} was closed with work left: "
                + (", ".join(words(r) for r in left) or "what it left is not said")
                for session, left in c.false_closes]
        return f"paused{since}, because " + ("; and because ".join(why) or "of something the runner does not name")
    return f"UNKNOWN: the runner does not say (state {c.state!r})"


def count(n: Optional[int]) -> str:
    return "UNKNOWN" if n is None else str(n)


def print_computer(f: rc.FinishedList) -> None:
    print(f"{f.hostname or 'this computer'}, runner build {f.build_id or 'unknown'}, read {clock(f.read_at)}")
    looked = (f"last pass {clock(f.pass_at)}" if f.pass_at is not None
              else "no pass since the runner started" if f.pass_told
              else "the runner does not say when it last looked")
    print(f"Closing: {closing_words(f.closing)}; {looked}")
    if f.coord_readable is not True:
        print("Coord: " + ("the runner has lost contact with it, so nothing closes" if f.coord_readable is False
                           else "the runner has not read it yet, or does not say"))
    print(f"Finished with the tab still open: {count(f.finished_open)}; for more than three hours: "
          f"{count(f.over_three_hours)}; for more than a day: {count(f.over_a_day)}")
    kept = sum(s.kept for s in f.sessions)
    if kept:
        print(f"Not counted there: {kept} that the user keeps (Hands off)")


# --------------------------------------------------------------------- the close

def tab_open(terminal_id: str, port, timeout: float) -> Optional[bool]:
    """Whether the runner still has this tab, or None when its list cannot be read."""
    try:
        status, text = rc.http_call("GET", "/terminals", port=port, timeout=timeout)
        rows, _ = load(text, door="GET /terminals", source=f"HTTP {status}").require_key("data.terminals")
    except (rc.NoAnswer, EnvelopeUnknown):
        return None
    if status != 200 or not isinstance(rows, list):
        return None
    return any(isinstance(t, dict) and t.get("id") == terminal_id for t in rows)


def gone(terminal_id: str, port, wait: bool) -> Optional[bool]:
    """Read back. `wait` gives a tab that is closing ten seconds to leave the list."""
    until = time.monotonic() + READ_BACK_WITHIN
    while True:
        still = tab_open(terminal_id, port, max(READ_BACK_ONE, until - time.monotonic()))
        if still is False:
            return True
        if not wait or time.monotonic() + READ_BACK_EVERY >= until:
            break
        time.sleep(READ_BACK_EVERY)
    return None if still is None else False


def refusal(text: str) -> tuple:
    """(result, words) of the runner's 200 answer: its own word, or one of OUTLIVED.
    (None, why) when it is unreadable."""
    try:
        data, _ = load(text, door="POST graceful-exit", source="runner").require_key("data")
        result = data.get("result") if isinstance(data, dict) else None
    except EnvelopeUnknown as e:
        return None, str(e)
    if not isinstance(result, str):
        return None, "the answer names no result"
    named = data.get("reasons") if isinstance(data.get("reasons"), list) else []
    reasons = [r for r in named if isinstance(r, str)] or [data.get("reason")]
    outlived = next((r for r in reasons if r in OUTLIVED), None)
    if result == "not_closed" and outlived:
        pids = data.get("processes") if isinstance(data.get("processes"), list) else []
        named = ", ".join(str(p) for p in pids)
        return outlived, OUTLIVED[outlived][1] + (f" (process {named})" if named else "")
    said = "; ".join(words(r) for r in reasons if isinstance(r, str) and r)
    if not said and result == "not_closed":
        if isinstance(data.get("closesAt"), int):
            said = f"only its quiet time is left; it closes at {clock(data['closesAt'])} if nothing changes"
        elif data.get("windDownOutcome") == "close_refused":
            said = "its session has ended, but its tab is still there; run this again to remove it"
    return result, said or result


def order(s: rc.Session) -> dict:
    """An order ends what was listed, and nothing that came into the tab since."""
    seen = {"claudeSessionId": s.claude_id, "finishedAt": s.finished_at}
    return {"anyway": True, **{k: v for k, v in seen.items() if v is not None}}


def close(s: rc.Session, port, anyway: bool) -> tuple:
    """Ask for one tab. (outcome, words). The outcome is `done`, `skipped` (the
    runner judged it and leaves it open), `failed`, `running` (the tab went and its
    Claude Code did not), or `unknown`."""
    global in_flight
    terminal = s.terminal_id
    until = clock(int((time.time() + EXIT_ANSWER_WITHIN) * 1000))
    in_flight = f"{who(s)}: the runner was asked to close it; it may still do so until {until}"
    asked, result, said = True, None, ""
    try:
        status, text = rc.http_call("POST", f"/terminals/{quote(terminal, safe='')}/graceful-exit",
                                    body=order(s) if anyway else None,
                                    port=port, timeout=EXIT_ANSWER_WITHIN)
        if status == 200:
            result, said = refusal(text)
        else:
            asked, said = False, f"HTTP {status}: {rc.error_text(text) or 'no reason given'}"
    except rc.NoAnswer as e:
        said = str(e)
    says_gone = result == "closed" or result in OUTLIVED
    left = gone(terminal, port, wait=says_gone or (asked and result is None))
    if left and result in OUTLIVED:
        return OUTLIVED[result][0], said
    if left:
        return "done", "the tab is gone" + ("" if result == "closed" else f" (the runner said: {said})")
    if left is None:
        return "unknown", f"the list of tabs could not be read (the runner said: {result or said})"
    if says_gone:
        return "failed", "the runner says it closed the tab, and the tab is still there"
    if asked and result is None:
        return "unknown", f"no usable answer, and the tab is still there: {said}"
    return ("skipped" if asked else "failed"), said


def record(path: str, s: rc.Session, outcome: str, said: str) -> None:
    """One line for the pass that triage-sessions.py records in coord. A line
    that cannot be written changes nothing about what was done."""
    row = {"terminal_id": s.terminal_id, "action": "close",
           "action_outcome": "failed" if outcome == "running" else outcome,
           "detail": {"message": said[:300]}}
    try:
        with open(path, "a", encoding="utf-8") as f:
            f.write(json.dumps(row) + "\n")
    except OSError as e:
        print(f"WARNING: {path}: {who(s)} is not recorded: {e}", file=sys.stderr)


# ----------------------------------------------------------------- which sessions

def same(a: Optional[str], b: str) -> bool:
    return a is not None and a.strip().casefold() == b.strip().casefold()


def named(sessions, which: str) -> list:
    """The sessions a person can mean by `which`: a name, or an id of eight characters or more."""
    by_name = [s for s in sessions if same(s.name, which)]
    if by_name or len(which) < 8:
        return by_name
    return [s for s in sessions if any((i or "").startswith(which) for i in (s.terminal_id, s.claude_id))]


def scope(sessions, prefixes, tabs) -> list:
    return [s for s in sessions
            if (not prefixes or any((s.terminal_id or "").startswith(p) for p in prefixes))
            and (not tabs or any(same(page, t) for page in (s.page_name, s.page) for t in tabs))]


def why_never(s: rc.Session, own: str) -> Optional[str]:
    """Why this tab is not asked for, whatever the order. None when it may be."""
    if s.terminal_id is None:
        return "the runner names no terminal for it"
    if s.terminal_id == own:
        return "this script runs in it"
    if s.decision == "elsewhere" and not s.kept:  # its tab may run another session by now
        return f"it is {why(s)}"
    return None


# --------------------------------------------------------------------------- main

def build_parser() -> argparse.ArgumentParser:
    ap = argparse.ArgumentParser(prog="runner-closing.py", description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    what = ap.add_mutually_exclusive_group()
    what.add_argument("--close", action="store_true")
    what.add_argument("--anyway", metavar="WHICH")
    ap.add_argument("--only", metavar="PREFIX[,PREFIX]")
    ap.add_argument("--tab", action="append", default=[], metavar="NAME")
    ap.add_argument("--port")
    ap.add_argument("--rows-out", metavar="FILE")
    return ap


def close_all(sessions, a, anyway: bool) -> tuple:
    """Ask for each of these and print each outcome. (exit code, verdict)."""
    global in_flight
    outcomes = []
    for s in sessions:
        outcome, said = close(s, a.port, anyway)
        outcomes.append(outcome)
        word = {"done": "CLOSED", "running": "STILL RUNNING", "unknown": "UNKNOWN"}.get(outcome, "STILL OPEN")
        print(f"  {word}: {who(s)}: {said}", flush=True)
        in_flight = ""
        if a.rows_out:
            record(a.rows_out, s, outcome, said)
    closed, running, unknown = (outcomes.count(o) for o in ("done", "running", "unknown"))
    if closed == len(outcomes):
        return DONE, f"DONE: {closed} closed."
    return STILL_OPEN, (f"NOT ALL: {closed} closed, {len(outcomes) - closed - running - unknown} still open, "
                        + (f"{running} still running without a tab, " if running else "") + f"{unknown} unknown.")


def run(a) -> tuple:
    """(exit code, the last line)."""
    prefixes = [p.strip() for p in a.only.split(",") if p.strip()] if a.only is not None else None
    if prefixes == [] or any(not t.strip() for t in a.tab) or (a.anyway is not None and not a.anyway.strip()):
        return USAGE, "USAGE: an empty name names nothing."
    answer = rc.closing(port=a.port)
    if answer.state == rc.OLDER:
        return OLDER, ("OLDER: this runner is older than the new closer and cannot say what holds its tabs. "
                       + answer.why)
    if answer.state != rc.ANSWERED:
        return UNREAD, f'UNKNOWN: the finished sessions could not be read, which is not "none". {answer.why}'
    found: rc.FinishedList = answer.value
    own = os.environ.get("QONTINUI_TERMINAL_ID", "")
    print_computer(found)
    if not found.sessions and found.finished_open:
        return UNREAD, (f"UNKNOWN: the runner counts {found.finished_open} finished session(s) with an open tab and has "
                        "not listed them yet. Nothing was asked for. Try again in a minute.")

    if a.anyway is not None:
        hits = named(scope(found.sessions, prefixes, a.tab), a.anyway)
        if len(hits) != 1:
            for s in hits:
                print(f"  {who(s)}")
            where = "that --only and --tab mean" if prefixes or a.tab else "here"
            return USAGE, f"USAGE: {a.anyway!r} names {len(hits)} of the finished sessions {where}; it must name one."
        never = why_never(hits[0], own)
        if never:
            return USAGE, f"USAGE: {who(hits[0])} cannot be ended here: {never}."
        print("\nEnding this tab, and with it whatever is named here:")
        print_session(hits[0])
        return close_all(hits, a, anyway=True)

    sessions = scope(found.sessions, prefixes, a.tab)
    if found.sessions and not sessions:
        print("\nThe finished sessions here:")
        for s in found.sessions:
            print(f"  {who(s)}")
        return NONE_MEANT, (f"NONE: --only or --tab means none of the {len(found.sessions)} finished session(s) here. "
                            "Nothing was asked for.")
    if not a.close:
        print()
        for s in sessions:
            print_session(s)
        return DONE, (f"LISTED: {len(sessions)} finished session(s) with an open tab"
                      + (f", of {len(found.sessions)} here." if len(sessions) != len(found.sessions) else "."))
    print()
    ask = []
    for s in sessions:
        left = why_never(s, own) or (None if s.decision in ("close", "list") else why(s))
        if left:
            print(f"  LEFT OPEN: {who(s)}: {left}")
        else:
            ask.append(s)
    print(f"Asking the runner to close {len(ask)} tab(s):", flush=True)
    return close_all(ask, a, anyway=False)


def main(argv) -> int:
    for stream in (sys.stdout, sys.stderr):  # a piped Windows console is cp1252
        reconfigure = getattr(stream, "reconfigure", None)
        if reconfigure is not None:
            reconfigure(encoding="utf-8", errors="backslashreplace")

    def stop(signum, _frame):
        raise Interrupted(signum)

    signals = [getattr(signal, n) for n in ("SIGTERM", "SIGINT", "SIGHUP") if hasattr(signal, n)]
    a = build_parser().parse_args(argv)
    try:
        for s in signals:
            signal.signal(s, stop)
        code, verdict = run(a)
        for s in signals:  # what is left to do is to print the verdict
            signal.signal(s, signal.SIG_IGN)
    except Interrupted as e:
        code = 128 + int(e.args[0])
        verdict = (f"INTERRUPTED by signal {e.args[0]}. "
                   + (f"UNKNOWN for {in_flight}. " if in_flight else "No request was under way. ")
                   + "Tabs without a line above were not asked for.")
    print(verdict, flush=True)
    return code


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
