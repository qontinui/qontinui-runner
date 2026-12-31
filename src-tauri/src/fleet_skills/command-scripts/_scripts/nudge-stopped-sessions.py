#!/usr/bin/env python3
"""Find the runner's terminal sessions that stopped before finishing; prompt
/next-move into them.

Usage: nudge-stopped-sessions.py [--send] [--cooldown-hours H] [--idle-min N]
                                 [--max N] [--only ID[,ID..]] [--json] [--port N]
                                 [--no-coord] [--no-gh] [--rows-out PATH]

A STOPPED session is idle at an empty prompt (not working) and not finished.
The screen is close-finished-sessions.py's, imported from beside this file, so
both overlord commands judge "busy", "empty prompt" and "finished" the same
way: a finish is read by that script's finish_state, one rule for both. Of its
verdicts, ACTIVE, REVIVED and FOOTER-ONLY are stopped, and so is a LIMITED
session whose usage-limit reset time has passed; CONTRADICTED (a finish the
session's own record contradicts) and CLOSEOUT / FOOTER-FINISHED (a finish only
its final reply states, which coord has not recorded) are nudged too, so
/next-move reconciles or records them. That screen leans to "not finished" when
unsure, which is the safe side for a close and the unsafe side for a nudge, so
this script adds its own holds: a finish no later turn reopened (finished, a
turn inside coord's 1 s stamp band, or a coord finish with no time whose final
message does not say work remains; one that does is CONTRADICTED, nudged
above), coord session_status waiting_human, and a last prompt that was a
/next-move that changed nothing. Before all of them comes the runner's own list
of finished sessions (GET /sessions/closing): a session it is about to close, or
has listed for the hourly job, is held whatever the screen reads. A runner
without that list leaves the row to the rules above.

A row whose last prompt is /next-move is held by what changed, not by a
clock. A /next-move followed by a work-class tool call (an edit, a commit, a
push, a PR write) made progress and is nudged again when it next stops. One
that only classified is futile: held 4 h after the first such nudge, 24 h
after the second, and read STUCK (reported, never nudged) at the third. An open
gate /next-move recorded on its intervention row holds the row until it closes;
a class-B row is held for the operator, a class-E row is a close candidate. A
pull request named in the final message that changed after the nudge releases a
futile hold. --cooldown-hours is the backstop: no futile or class-B hold
outlasts it. Coord is read through the coord-revive skill's `call` verb (the
session's own .mcp.json nonce, nothing minted) and pull requests through `gh`;
an unreadable read leaves the transcript verdict standing, annotated UNKNOWN.
Only a STUCK row is left for the operator.

The report is always printed. --send then types `/next-move` into each STOPPED
row through POST /terminals/{id}/submit-prompt, re-screening the row
immediately before (a 3-second output sample, then one last empty-prompt check
on the final screen) and reading the slash command back from the transcript.
Read-only unless --send. Stdlib, plus bash and the coord-revive skill for the
coord reads and `gh` for the PR reads. The command /nudge-stopped-sessions
documents the verdicts and the evidence they rest on.

Exit codes: 0 done (every attempted nudge verified), 1 a nudge was skipped or
did not verify, 3 UNKNOWN: the runner could not be read (nothing screened), or
--send was refused because /restart-readiness or its restart_prep block could
not be read. An operator restart prepare in force makes --send type nothing and
exit 0: its paused sessions read STOPPED, and /next-move would end the pause.
"""
import argparse
import datetime as dt
import http.client
import importlib.util
import json
import os
import re
import subprocess
import sys
import time
import urllib.error
import urllib.request

try:
    from zoneinfo import ZoneInfo, ZoneInfoNotFoundError
except ImportError:  # Python < 3.9: a named zone is then unreadable, so the reset is UNKNOWN
    ZoneInfo, ZoneInfoNotFoundError = None, Exception

# The helper runs from a provisioned skill directory, which must not collect a __pycache__.
sys.dont_write_bytecode = True
_here = os.path.dirname(os.path.abspath(__file__))
_spec = importlib.util.spec_from_file_location("cfs", os.path.join(_here, "close-finished-sessions.py"))
cfs = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(cfs)
import runner_closing  # noqa: E402  (cfs put lib/ on sys.path)
from envelope import EnvelopeUnknown, unwrap_mcp_text  # noqa: E402
try:
    from git_scope import git_scope_env  # noqa: E402
except ImportError:  # the command-scripts carrier does not ship it: strip the core three
    def git_scope_env(base=None):
        src = os.environ if base is None else base
        return {k: v for k, v in src.items() if k not in ("GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR")}

PROMPT = "/next-move"
# The close-screen verdicts judge() may turn into STOPPED. CONTRADICTED is a finish
# the session's own record contradicts, and CLOSEOUT / FOOTER-FINISHED a finish only
# its final reply states: the close screen never closes them (finished-criteria
# conditions 1 and 4), so /next-move reconciles them, and its class E records the
# finish the next close pass closes.
STOPPED_FROM = {"ACTIVE", "REVIVED", "FOOTER-ONLY", "CONTRADICTED", "CLOSEOUT", "FOOTER-FINISHED"}
# The finish_state states nudge holds: a nudge into a finished session reopens it.
# in_band is the close screen's revival and nudge's hold: each keeps its safe side.
HOLD_STATES = ("finished", "in_band", "unconfirmed")
# /next-move as the transcript records a slash command that RAN. Only this form
# verifies a send: pasted text that never ran as a command is a plain message.
NEXT_MOVE_RAN = re.compile(r"<command-name>/next-move</command-name>")
# Either form, for the nudge holds, where reading too much as a nudge is the safe side.
# One definition, shared with the transcript's segment counts.
NEXT_MOVE_ANY = cfs.NEXT_MOVE_PROMPT
# The backstop: no hold that waits on nothing outlasts it (--cooldown-hours).
BACKSTOP_H = 48.0
# The futile-nudge holds: after the 1st, after the 2nd. The 3rd reads STUCK.
BACKOFF_H = (4.0, 24.0)
STUCK_STRIKES = len(BACKOFF_H) + 1
# Pull request references in a final message: owner/repo#N, repo#N (the session
# repo's owner) or a bare #N (the session repo). A #N after a word naming a
# lint check, step or phase is not a PR.
PR_REF_RE = re.compile(r"(?<![\w/#.-])(?:([A-Za-z0-9_.-]+/)?([A-Za-z0-9_.-]*[A-Za-z][A-Za-z0-9_.-]*))?#(\d{1,6})\b")
NOT_PR_WORD = re.compile(r"\b(?:checks?|lints?|steps?|phases?|rules?|items?|occurrences?|cases?|rows?|issues?|no\.?)"
                         r"(?:\s+\d+[a-z]?)?\s*$", re.I)
# A file name followed by an anchor (README.md#3) is not a repo.
FILE_NAME = re.compile(r"\.(?:md|py|rs|ts|tsx|js|json|ya?ml|toml|txt|html?|sh|ps1)$", re.I)
MAX_PRS = 5
UUID_RE = re.compile(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$")
# Above coord-revive.sh's own 60 s call budget, so the door answers first.
DOOR_TIMEOUT_S = 75
# "You've hit your session limit · resets 5:40pm (Europe/Berlin)": a time of day,
# meaning the next such moment after the notice.
RESET_RE = re.compile(r"\bresets\s+(\d{1,2})(?::(\d{2}))?\s*([ap]m)\b\s*(?:\(([^)]+)\))?", re.I)
# "You've hit your weekly limit · resets Nov 4, 10pm (Europe/Berlin)": a date and
# a time with no year. The year is the one that puts the reset after the notice.
DATED_RESET_RE = re.compile(
    r"\bresets\s+([A-Za-z]{3,9})\.?\s+(\d{1,2}),?\s+(?:at\s+)?(\d{1,2})(?::(\d{2}))?\s*([ap]m)\b\s*(?:\(([^)]+)\))?",
    re.I)
MONTH_NAMES = ("january", "february", "march", "april", "may", "june", "july", "august", "september",
               "october", "november", "december")
# No usage limit resets further out than this from its notice (the weekly one
# is at most 7 days). A date that would is misread, and reads UNKNOWN.
DATED_RESET_MAX = dt.timedelta(days=31)
RESET_GRACE_MS = 2 * 60000
# A report whose HEADLINE (its first sentence) says the assignment came out
# with nothing owed: "No follow-up PR is needed for #1550, so I opened none and
# changed nothing." Every accepted phrase names the follow-up itself, because a
# bare "made no changes" or "nothing to do" is just as often the start of a
# refusal ("I made no changes: the push was refused").
COMPLETE_RE = re.compile(
    r"\bno follow-?up (?:PR |pull request |changes? |work )?(?:is |was )?(?:needed|required|owed)\b"
    r"|\bfollow-?up (?:PR |pull request )?(?:for \S+ )?(?:isn't|is not|wasn't|was not) (?:needed|required)\b"
    r"|\bnothing (?:that )?needs a follow-?up\b"
    r"|\bfound (?:nothing|no follow-?up work) to (?:follow up|add)\b|\bfound no follow-?up work\b"
    r"|\bmade no follow-?up changes\b"
    r"|\bnothing (?:is |was )?(?:left )?owed\b", re.I)
# A hedge inside the headline sentence turns it into a partial result.
HEADLINE_HEDGE = re.compile(r"\b(?:but|however|except|though|although|yet|until|unless|once|then|still)\b", re.I)
# Something left for someone to act on, anywhere in the message.
OPERATOR_ITEM_RE = re.compile(
    r"\bneeds? (?:a |an |your |one more )?(?:decision|approval|review|answer|change|fix|vetting)\b"
    r"|\bstill needs?\b|\bopen item\b|\bfor the operator\b|\boperator (?:must|should|needs to)\b|\boperator-run\b"
    r"|\b(?:is|are) blocked\b|\bblocks?\b|\bblocking\b|\bremains? open\b|\bmissing\b"
    r"|\bnot (?:yet )?(?:done|finished|complete|started|implemented)\b|\bunstarted\b|\bunimplemented\b"
    r"|\bdeferred\b|\bremaining\b|\bleft to do\b|\bran out of\b|\bis next\b|\bis red\b"
    r"|\bfailed\b|\brefused\b|\bunable to\b"
    r"|\bcan(?:'t|not) (?:finish|complete|land|push|read|merge|run)\b"
    r"|\bcould(?:n't| not) (?:finish|complete|land|push|read|merge|run)\b", re.I)
SENTENCE_END = re.compile(r"(?<=[.!?])\s|\n")
# A printed reset this close before the message is the same moment, rounded; not tomorrow.
RESET_ROUNDING = dt.timedelta(minutes=5)


# ---------------------------------------------------------------- rules
def _reset_zone(name):
    """The zone a reset notice named: a ZoneInfo, False when there is none to
    read (no zoneinfo module, or no such zone), or None when it named none
    (the local zone then applies)."""
    if not name:
        return None
    if ZoneInfo is None:
        return False
    try:
        return ZoneInfo(name.strip())
    except (ZoneInfoNotFoundError, ValueError):
        return False


def _hour24(h12, minute, ampm):
    """The 24-hour clock hour of `h12` `ampm`, or None when it is not a time."""
    if not 1 <= h12 <= 12 or minute > 59:
        return None
    return h12 % 12 + (12 if ampm.lower() == "pm" else 0)


def _month(name):
    """1-12 for a month name or its abbreviation of 3+ letters, else None."""
    name = name.lower()
    return next((i for i, full in enumerate(MONTH_NAMES, 1) if full.startswith(name)), None)


def _instant(wall, zone):
    """Epoch seconds of the naive wall time `wall` in `zone` (None: the local
    zone), at the offset in force AT that wall time, so a DST change between
    the notice and the reset is counted. A wall time the clocks pass twice
    (they go back) or skip (they go forward) has two readings; this is the
    LATER one, so an ambiguous reset never releases a row early."""
    def reading(fold):
        w = wall.replace(fold=fold)
        return (w.replace(tzinfo=zone) if zone else w.astimezone()).timestamp()
    return max(reading(0), reading(1))


def _first_reset_ms(walls, zone, said_ms):
    """Epoch ms of the first of `walls` (naive, in order) not before the
    notice, allowing for the printed time's rounding; None when none is.
    Compared as instants, never as wall clocks, which disagree across DST."""
    floor_s = said_ms / 1000 - RESET_ROUNDING.total_seconds()
    for wall in walls:
        t = _instant(wall, zone)
        if t >= floor_s:
            return t * 1000
    return None


def limit_reset_ms(final_text, said_ms):
    """Epoch ms at which the limit named in `final_text` (said at `said_ms`)
    resets, or None when the reset time cannot be read. The first reset
    phrase in the tail decides, whichever form it takes: a time of day is the
    next such moment after the notice; a date with no year is in the year that
    puts it after the notice, and no more than DATED_RESET_MAX after it."""
    if not said_ms:
        return None
    tail = final_text[-300:]
    found = [m for m in (DATED_RESET_RE.search(tail), RESET_RE.search(tail)) if m]
    if not found:
        return None
    m = min(found, key=lambda x: x.start())
    dated = m.re is DATED_RESET_RE
    month = _month(m.group(1)) if dated else None
    h12, minute, ampm, zone_name = (m.group(3), m.group(4), m.group(5), m.group(6)) if dated else m.groups()
    minute = int(minute or 0)
    hour = _hour24(int(h12), minute, ampm)
    zone = _reset_zone(zone_name)
    if hour is None or zone is False or (dated and month is None):
        return None
    said = dt.datetime.fromtimestamp(said_ms / 1000, zone)  # the notice's wall time; zone None = local
    # The candidates start one day (one year) BEFORE the notice's, so a printed
    # time rounded back across midnight (New Year) is still within the rounding
    # allowance rather than pushed a day (a year) out.
    if not dated:
        day = said.date()
        return _first_reset_ms([dt.datetime.combine(day + dt.timedelta(days=k), dt.time(hour, minute))
                                for k in (-1, 0, 1)], zone, said_ms)
    walls = []
    for year in (said.year - 1, said.year, said.year + 1):
        try:
            walls.append(dt.datetime(year, month, int(m.group(2)), hour, minute))
        except ValueError:  # Feb 30, or Feb 29 off a leap year
            continue
    reset = _first_reset_ms(walls, zone, said_ms)
    if reset is None or reset - said_ms > DATED_RESET_MAX.total_seconds() * 1000:
        return None
    return reset


def completion(verdict, tx):
    """The headline phrase that reports the assignment complete with nothing
    owed, or None. Only for a row the screen read as ACTIVE or FOOTER-ONLY
    with no 'work remains' veto in its final message."""
    if verdict not in ("ACTIVE", "FOOTER-ONLY") or not tx or not tx["final_text"].strip():
        return None
    if tx["last_prompt"] and (tx.get("final_text_at") or 0) < tx["last_prompt"]:
        return None  # the report predates the last instruction (a later turn wrote no text)
    text = cfs.normalize(tx["final_text"])
    # The screen reads its "work remains" phrases near the end only; a
    # completion needs them absent from the whole message. Read through
    # cfs.neg_hits, so its masks (a recorded next step, a watched unmerged PR)
    # are the screen's: a raw NEG_RE search would veto what phrase_hits reads clean.
    # The unfinished-work arms read the code-free message, as phrase_hits gives them.
    codefree = cfs.normalize(cfs.strip_code(tx["final_text"]))
    if cfs.neg_hits(text, fact_text=codefree) or cfs.phrase_hits(tx["final_text"])[1] \
            or OPERATOR_ITEM_RE.search(text):
        return None
    headline = SENTENCE_END.split(text.strip(), 1)[0]
    if HEADLINE_HEDGE.search(headline):
        return None
    m = COMPLETE_RE.search(headline)
    return m.group(0) if m else None


def finished_hold(fs, now_ms, backstop_h):
    """HELD, for a finish the screens share (cfs.finish_state) that a nudge must
    not reopen: finished, in_band (a turn inside coord's stamp band, which the
    close screen keeps open) or unconfirmed (coord says finished with no time to
    weigh a turn against). A finish older than the backstop says so."""
    if fs.state == "in_band":
        base = (f"coord session_status=finished ({cfs.fmt_age(fs.at)} ago), no prompt since outside that "
                "stamp's 1 s band")
    else:
        base = "; ".join(fs.why)
    if fs.at and (now_ms - fs.at) / 3600000 >= backstop_h:
        base += f"; finished marker stale ({cfs.fmt_age(fs.at)})"
    return "HELD", [cfs.coded("held.runner_finished" if fs.by == "marker" else "held.coord_finished", base)]


def nudge_hold(tx, now_ms, backstop_h, ext):
    """(verdict, reason) for a row whose last prompt is /next-move, or None
    when the row should be screened as usual (progress, or a hold that ran
    out). `ext` is external_signals()'s dict, or None when not read."""
    last = tx["last_prompt"]
    age_h = (now_ms - last) / 3600000
    unknown = []
    if ext is not None:
        unknown = list(ext.get("unknown") or [])
        if ext.get("open_gate"):
            gid, kind = ext["open_gate"]
            return "HELD", cfs.coded("held.awaiting_gate", f"awaiting gate {gid} ({kind}), recorded by the last /next-move")
        cls = ext.get("stop_class")
        if cls == "E":
            return "HELD", cfs.coded("held.class_e", f"last /next-move found nothing owed (class E, intervention "
                                     f"{ext.get('intervention_id', '?')[:8]}): close candidate, not nudged")
        if cls == "B" and age_h < backstop_h:
            return "HELD", cfs.coded("held.class_b", f"operator decision pending (class B, intervention "
                                     f"{ext.get('intervention_id', '?')[:8]}); backstop {backstop_h:g}h")
    note = f"; {'; '.join(unknown)}" if unknown else ""
    work = tx.get("work_tools_since_nudge") or 0
    if work:
        return None, cfs.coded("stopped.progress_since_nudge",
                               f"last /next-move made progress ({work} work tool call(s)){note}")
    streak = max(tx.get("nudge_streak") or 0, 1)
    if streak >= STUCK_STRIKES:
        return "STUCK", cfs.coded("stuck.no_progress_strikes", f"{streak} /next-move nudges in a row made no progress; "
                                  f"for the operator, not nudged again{note}")
    hold = min(BACKOFF_H[streak - 1], backstop_h)
    closed = (ext or {}).get("gate_closed")
    if closed:
        return None, cfs.coded("stopped.gate_closed", f"gate {closed[0]} ({closed[1]}) recorded by the last /next-move "
                               f"went {closed[2]} (strike {streak}){note}")
    released = (ext or {}).get("pr_changed")
    if released:
        return None, cfs.coded("stopped.pr_changed", f"PR {released} changed since the last /next-move (strike {streak}){note}")
    if age_h < hold:
        return "HELD", cfs.coded("held.no_progress", f"last /next-move made no progress (strike {streak}, "
                                 f"{cfs.fmt_age(last)} ago, held {hold:g}h){note}")
    return None, cfs.coded("stopped.hold_expired", f"no-progress hold expired (strike {streak}, held {hold:g}h){note}")


def progress_since_nudge(tx):
    """Whether the /next-move that is this row's last prompt led to work: True
    after a work-class tool call, False when the session answered it and did no
    work. None when that was not measured: no transcript read, a later prompt, or
    a /next-move with no real reply (cfs.nudge_replied). nudge_streak is not a
    substitute for the reply: it counts the run of nudges, so an earlier strike
    keeps it above zero when the newest /next-move never ran."""
    if not tx or not NEXT_MOVE_ANY.search((tx.get("last_prompt_text") or "").strip()):
        return None
    if tx.get("work_tools_since_nudge"):
        return True
    return False if tx.get("nudge_replied") else None


def nudge_measured_at(tx, progress):
    """Epoch ms of the /next-move that progress_since_nudge measured: the
    transcript's last prompt. None when nothing was measured. coord credits a
    measurement to a nudge only when this is at or after the nudge's row, so a
    nudge typed that never landed is not credited with the one before it."""
    if progress is None or not tx:
        return None
    at = tx.get("last_prompt")  # cfs.ms(): a float of epoch ms
    if isinstance(at, bool) or not isinstance(at, (int, float)) or not 0 < at < float("inf"):
        return None
    return int(at)


def progress_tx(row):
    """The transcript facts of a row judge() does not read: None when unreadable,
    which is a row with no measurement, never a failed pass."""
    try:
        return cfs.transcript_facts(row) if row else None
    except Exception:  # noqa: BLE001 - a measurement must not take the screen down
        return None


def status_hold(facts, tx, now_ms, backstop_h):
    """(verdict, reasons) when coord's waiting_human status, or a finish the
    close screen's own rule (cfs.finish_state) says a nudge must not reopen,
    holds the row, else None. That rule weighs one finish time (coord's where
    usable, else the runner mark's) against the last prompt and any other
    turn-opening record; judge's docstring says which states hold."""
    if facts.get("sessionStatus") == "waiting_human":
        return "HELD", [cfs.coded("held.waiting_human", "coord session_status=waiting_human: a pending operator question")]
    fs = cfs.finish_state(facts, facts, tx, now_ms, cfs.finish_hits(facts, facts, tx, now_ms))
    if fs is not None and fs.state in HOLD_STATES:
        return finished_hold(fs, now_ms, backstop_h)
    return None


def judge(verdict, reasons, facts, tx, now_ms, cooldown_h, include_complete=False, ext=None):
    """(nudge verdict, reasons) for one screened row: STOPPED, a row that needs
    no /next-move (HELD, NO-TASK, COMPLETE, STUCK), or the screen's own verdict
    when the row is not a stopped session at all.

    `facts` carries the registry's `finished` / `finishedAt` and coord's
    `sessionStatus` / `sessionStatusSince`. A finish is judged by the close
    screen's own rule, cfs.finish_state (plan Phase 6), so the two screens read
    one finish time (coord's where usable, else the runner mark's) and one
    revival. A nudge into a finished session reopens it (/next-move reads an
    owed item it cannot prove as owed), so a `finished` row is held, and so are
    `in_band` (inside coord's stamp band, which close keeps open) and
    `unconfirmed` (coord says finished with no time to weigh a turn against). A
    `revived` row is not held: a turn after the finish (a prompt, a Session Bus
    delivery, its own scheduled wake, or work long past it) already reopened it.
    A `contradicted` row is nudged, its reason naming both signals: /next-move
    reconciles them, where the close screen never closes it. CLOSEOUT and
    FOOTER-FINISHED rows (a finish only the final reply states) are nudged so
    /next-move records the finish. coord's waiting_human holds before any of
    that, the /next-move holds still apply to a row about to be nudged, and STUCK
    still ends a run of futile nudges.
    `cooldown_h` is the backstop (None: BACKSTOP_H); `ext` is the coord/PR
    signals for a row whose last prompt is /next-move (None: not read)."""
    backstop_h = BACKSTOP_H if cooldown_h is None else cooldown_h
    # A held or finished row is never LIMITED. triage-sessions.py's
    # hand_off_limited types /next-move into every row this returns LIMITED,
    # and a nudge into a finished session reopens it, so the holds come before
    # any LIMITED answer, whatever the reset says. A /next-move that got only
    # the limit notice never ran its turn, so it revives nothing: the row is
    # weighed against the newest prompt that did run (cfs.last_ran_prompt).
    if verdict == "LIMITED":
        ht = tx
        if tx:
            # The limit notice is Claude Code's own record, not work, so finish_state's
            # kept-working test is not read on this path: only a turn reopens the row.
            ht = dict(tx, last_asst=None)
            ran_at = tx.get("last_ran_prompt", tx.get("last_prompt"))
            if ran_at != tx.get("last_prompt"):
                ht["last_prompt"] = ran_at or 0
                # finish_state reads any turn-opening record as a revival, and the
                # never-ran /next-move is the newest one: it is skipped there too.
                if tx.get("last_turn_open") == tx.get("last_prompt"):
                    ht["last_turn_open"] = ran_at or 0
        held = status_hold(facts, ht, now_ms, backstop_h)
        if held:
            # name the skipped /next-move only when it is what held the row
            note = (["a later /next-move got only the limit notice, so it revives nothing"]
                    if tx and ht["last_prompt"] != tx.get("last_prompt")
                    and not status_hold(facts, dict(tx, last_asst=None), now_ms, backstop_h) else [])
            return held[0], held[1] + note + reasons
    limited = verdict == "LIMITED"
    if limited:
        # A screen that ends on an open usage-limit menu (cfs.MENU_OPEN_LINE, from
        # either of the close screen's LIMITED arms) stays LIMITED whatever the
        # reset says: /next-move typed into it would choose an option, and
        # triage's limit step is the one that answers it: Esc and the runner's
        # hand-off, or the menu's wait option chosen by its text.
        if cfs.MENU_OPEN_LINE in reasons:
            return "LIMITED", reasons + [cfs.coded("limited.menu_open_left_to_triage",
                                                   "left to triage's limit step, which answers the menu, whatever the reset")]
        if tx is None:
            return "LIMITED", reasons + [cfs.coded("limited.transcript_unreadable", "transcript unreadable at re-check")]
        # When the notice was written: a later tool-only turn moves last_asst
        # but not the final text.
        reset = limit_reset_ms(tx["final_text"], tx.get("final_text_at") or tx["last_asst"])
        if reset is None:
            return "LIMITED", reasons + [cfs.coded("limited.reset_unreadable", "reset time unreadable")]
        if now_ms < reset + RESET_GRACE_MS:
            return "LIMITED", reasons + [cfs.coded("limited.not_reset",
                                                   f"resets in {(reset + RESET_GRACE_MS - now_ms) / 60000:.0f}m")]
        reasons = [cfs.coded("limited.reset_passed", f"usage limit reset {cfs.fmt_age(reset)} ago")] + reasons
    elif verdict not in STOPPED_FROM:
        return verdict, reasons
    if tx is not None and not tx.get("task_prompts"):
        return "NO-TASK", [cfs.coded("no_task.builtin_only", "never given a task: no prompt beyond built-in commands "
                                     "Claude Code answered itself (/model, /effort, /clear, ...)")] + reasons
    held = status_hold(facts, tx, now_ms, backstop_h)
    if held:
        return held[0], held[1] + reasons
    # The close screen's own finish rule (one rule for both screens, plan Phase 6).
    fs = cfs.finish_state(facts, facts, tx, now_ms, cfs.finish_hits(facts, facts, tx, now_ms))
    if fs is not None and fs.state == "contradicted":
        # Both signals are named; /next-move reconciles them (class E re-finishes, class A works on).
        reasons = [cfs.coded("contradicted.nudged_to_reconcile",
                             "a finish its own record contradicts: nudged so /next-move reconciles it")] + [
            w for w in cfs.finish_coded(fs) if w not in reasons] + reasons
    elif fs is not None:  # revived: a turn after the finish already reopened it
        reasons = [w for w in cfs.finish_coded(fs) if w not in reasons] + reasons
    last_prompt = (tx or {}).get("last_prompt") or 0
    # A /next-move answered by a usage-limit notice never ran, so it holds nothing.
    if tx and last_prompt and not limited and NEXT_MOVE_ANY.search(tx["last_prompt_text"].strip()):
        v, why = nudge_hold(tx, now_ms, backstop_h, ext)
        if v:
            return v, [why] + reasons
        reasons = [why] + reasons
    if verdict in ("CLOSEOUT", "FOOTER-FINISHED"):
        # judge's include_complete arm, for a finish the close screen found in the reply's own
        # words and withheld because coord has not recorded it (finished-criteria condition 1).
        return "STOPPED", [cfs.coded("stopped.finish_in_reply_not_coord",
                                     "finished in its final reply, not in coord: nudged so /next-move records the "
                                     "finish")] + reasons
    done = completion(verdict, tx)
    if done:
        if include_complete:
            return "STOPPED", [cfs.coded("stopped.complete_include",
                                         f"complete but not marked finished ({done!r}); nudged to record it")] + reasons
        return "COMPLETE", [cfs.coded("complete.unmarked", f"final report says the work is done, nothing owed: {done!r}; "
                                      "not marked finished")] + reasons
    return "STOPPED", reasons


# ---------------------------------------------------------------- coord and PR signals
class SignalUnknown(Exception):
    """A coord or gh read that could not be made or not be read. `door_verdict`
    is coord-revive.sh's own whole `coord-revive: <verb> -> <VERDICT> ...` line
    when the door printed one (None otherwise), so a caller can tell a call the
    door never carried from one it may have, without the 80-character cut.
    `tool_text` is the tool's own error text, uncut, when coord answered the
    call with an error result (None otherwise), so a caller can read a
    structured refusal the message's cut would end before."""

    def __init__(self, message, door_verdict=None, tool_text=None):
        super().__init__(message)
        self.door_verdict = door_verdict
        self.tool_text = tool_text


def _bash():
    """bash to spawn: `bash` off Windows; on Windows Git for Windows' bin\\bash.exe
    (its usr\\bin\\bash.exe starts with PATH set to System32 alone, where `bash`
    is WSL's launcher), found beside `git` on PATH or under Program Files.
    None when no Git Bash is found: never System32's or WindowsApps' launcher.
    These are the two common arms of the repository's full bash resolver, which
    the command-scripts skill does not carry."""
    if sys.platform != "win32":
        return "bash"
    import shutil
    roots = []
    git = shutil.which("git")
    if git:
        d = os.path.dirname(os.path.realpath(git))
        roots += [os.path.dirname(d), os.path.dirname(os.path.dirname(d))]
    roots += [os.path.join(r, "Git") for r in (os.environ.get("ProgramFiles"), os.environ.get("ProgramW6432"),
                                                r"C:\Program Files") if r]
    if os.environ.get("LOCALAPPDATA"):
        roots.append(os.path.join(os.environ["LOCALAPPDATA"], "Programs", "Git"))
    for root in roots:
        c = os.path.join(root, "bin", "bash.exe")
        # Only a Git for Windows tree: it carries cmd\git.exe beside bin\bash.exe.
        if os.path.isfile(c) and os.path.isfile(os.path.join(root, "cmd", "git.exe")):
            return c
    return None


def coord_door():
    """argv prefix for `coord-revive.sh call`, found beside this script: from
    the provisioned skills tree (_scripts/../../coord-revive/) or from the
    repository (scripts/../.claude/skills/coord-revive/). $NSS_COORD_DOOR names
    an executable taking the same `call <tool> <json>` argv instead. None when
    neither exists."""
    override = os.environ.get("NSS_COORD_DOOR")
    if override:
        return [override]
    for rel in (("..", "..", "coord-revive"), ("..", ".claude", "skills", "coord-revive")):
        c = os.path.normpath(os.path.join(_here, *rel, "coord-revive.sh"))
        if os.path.isfile(c):
            bash = _bash()
            return [bash, c.replace("\\", "/")] if bash else None
    return None


def coord_call(tool, args):
    """One coord MCP tool over the session's own .mcp.json nonce. The body,
    or SignalUnknown naming why it could not be read."""
    door = coord_door()
    if door is None:
        raise SignalUnknown("no coord-revive.sh beside this script, or no Git Bash to run it")
    payload = json.dumps(args, separators=(",", ":"))
    env = None
    if sys.platform == "win32" and len(door) == 2:
        # msys bash drops an argv entry holding double quotes, so pass the JSON in the environment.
        env = {**os.environ, "NSS_TOOL_ARGS": payload}
        cmd = [door[0], "-c", 'exec "$BASH" "$0" call "$1" "$NSS_TOOL_ARGS"', door[1], tool]
    else:
        cmd = door + ["call", tool, payload]
    try:
        p = subprocess.run(cmd, capture_output=True, text=True, encoding="utf-8", errors="replace",
                           timeout=DOOR_TIMEOUT_S, env=env)
    except (OSError, subprocess.TimeoutExpired) as e:
        raise SignalUnknown(f"{tool}: {type(e).__name__}") from None
    if p.returncode != 0:
        tail = ((p.stderr or p.stdout).strip().splitlines() or ["no output"])[-1]
        verdicts = [ln.strip() for ln in (p.stderr or "").splitlines() if ln.startswith("coord-revive: ")]
        raise SignalUnknown(f"{tool}: door exit {p.returncode} ({tail[:80]})", verdicts[-1] if verdicts else None)
    try:
        body = unwrap_mcp_text(json.loads(p.stdout), door=tool)
    except ValueError as e:
        raise SignalUnknown(f"{tool}: {str(e)[:100]}") from None
    except EnvelopeUnknown as e:
        raise SignalUnknown(f"{tool}: {str(e)[:100]}", tool_text=e.tool_text) from None
    if not isinstance(body, dict):
        raise SignalUnknown(f"{tool}: body is not an object")
    return body


def regrade_gate_ids(evidence):
    """The ids of the re-grade gate alone (a 4h timer, not a wait)."""
    regrade = (evidence or {}).get("regrade")
    f = regrade.get("gate_id") if isinstance(regrade, dict) else None
    return [g for g in re.split(r"[\s,]+", f.strip().lower()) if g] if isinstance(f, str) else []


def recorded_gate_ids(evidence):
    """The gate ids /next-move recorded on an intervention row: its re-grade
    gate and its wait gates. A field may hold several ids joined by commas."""
    ids = []
    regrade = (evidence or {}).get("regrade")
    wait = (evidence or {}).get("wait_gates")
    fields = [regrade.get("gate_id")] if isinstance(regrade, dict) else []
    fields += [w.get("gate_id") for w in wait if isinstance(w, dict)] if isinstance(wait, list) else []
    for f in fields:
        if isinstance(f, str):
            ids += [g for g in re.split(r"[\s,]+", f.strip().lower()) if g]
    return list(dict.fromkeys(ids))


def gate_signals(session_id, nudged_ms, ext):
    """Fill `ext` from the newest intervention row for this Claude session:
    its stop class, and the first of its recorded gates still open. Only a row
    observed at or after the last /next-move counts; an older one says nothing
    about that nudge."""
    body = coord_call("coord_overlord_interventions", {"claude_code_session_id": session_id, "limit": 1})
    rows = body.get("interventions")
    if not isinstance(rows, list):
        raise SignalUnknown("coord_overlord_interventions: no interventions list")
    if not rows:
        ext["unknown"].append("no intervention row for this session in this tenant")
        return
    row = rows[0]
    try:
        observed = cfs.ms(row.get("observed_at") or row.get("recorded_at") or "")
    except ValueError:
        raise SignalUnknown("coord_overlord_interventions: unreadable observed_at") from None
    if observed < nudged_ms - 60000:
        ext["unknown"].append("the newest intervention row predates the last /next-move")
        return
    ext["stop_class"] = row.get("stop_class")
    ext["intervention_id"] = str(row.get("intervention_id") or row.get("id") or "")
    regrades = set(regrade_gate_ids(row.get("evidence")))
    for gid in recorded_gate_ids(row.get("evidence")):
        if not UUID_RE.match(gid):
            ext["unknown"].append(f"gates UNKNOWN (gate {gid[:8]} recorded without its full id)")
            continue
        gates = coord_call("coord_gate_list", {"gate_id": gid, "open_only": False, "include_archived": True})
        found = gates.get("gates")
        if not isinstance(found, list):
            raise SignalUnknown("coord_gate_list: no gates list")
        if not found:
            ext["unknown"].append(f"gates UNKNOWN (gate {gid[:8]} not found in this tenant)")
            continue
        g = found[0]
        if g.get("verdict") == "open" and g.get("muted"):
            ext["unknown"].append(f"gate {gid[:8]} is open but muted, so it holds nothing")
        elif g.get("verdict") == "open":
            ext["open_gate"] = (gid[:8], g.get("predicate_kind") or "?")
            return
        else:
            try:
                closed = cfs.ms(g.get("cleared_at") or "")
            except ValueError:
                closed = None
            # The re-grade gate clears on its 4h timer: that is a clock, not a change.
            if closed and closed > nudged_ms and not ext.get("gate_closed") and gid not in regrades:
                ext["gate_closed"] = (gid[:8], g.get("predicate_kind") or "?", g.get("verdict"))


def session_repo(cwd):
    """owner/name of the repository the session works in, or None."""
    if not cwd:
        return None
    try:
        url = subprocess.run(["git", "-C", cwd, "remote", "get-url", "origin"], capture_output=True,
                             text=True, encoding="utf-8", errors="replace", timeout=20, env=git_scope_env()).stdout.strip()
    except (OSError, subprocess.TimeoutExpired):
        return None
    m = re.search(r"[:/]([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+?)(?:\.git)?/?$", url)
    return m.group(1) if m else None


def pr_refs(text, repo):
    """Up to MAX_PRS owner/repo#N references named in `text`, in order. `repo`
    is the session's owner/name (or a callable returning it, read only when a
    reference needs it); a reference it cannot resolve is dropped."""
    refs = []
    text = text or ""
    for m in PR_REF_RE.finditer(text):
        owner, name, n = m.group(1), m.group(2), m.group(3)
        if not name and NOT_PR_WORD.search(text[max(0, m.start() - 20):m.start()]):
            continue
        if name and FILE_NAME.search(name):
            continue
        if owner:
            full = f"{owner}{name}"
        else:
            if callable(repo):
                repo = repo()
            if not repo:
                continue
            full = f"{repo.split('/')[0]}/{name}" if name else repo
        ref = f"{full}#{n}"
        if ref not in refs:
            refs.append(ref)
        if len(refs) == MAX_PRS:
            break
    return refs


def pr_moved_at(pr):
    """Epoch ms of the newest change that could unblock a waiting session: the
    PR merged or closed, or a commit landed on its head. Comments, labels and
    reviews move `updatedAt` too, so it is not read. None when none is known."""
    times = [pr.get("mergedAt"), pr.get("closedAt")]
    commits = pr.get("commits")
    if isinstance(commits, list) and commits and isinstance(commits[-1], dict):
        times.append(commits[-1].get("committedDate"))
    known = [cfs.ms(t) for t in times if isinstance(t, str) and t]
    return max(known) if known else None


def pr_signals(tx, since_ms, ext):
    """Set ext["pr_changed"] to the first referenced PR that merged, closed or
    got a new commit after `since_ms` (the end of the /next-move turn, so the
    turn's own pushes do not count). A gh failure is UNKNOWN for that PR and
    releases nothing. $NSS_GH names the gh executable (tests use a fake)."""
    gh = os.environ.get("NSS_GH") or "gh"
    for ref in pr_refs(tx.get("final_text"), lambda: session_repo(tx.get("cwd"))):
        repo, n = ref.rsplit("#", 1)
        try:
            p = subprocess.run([gh, "pr", "view", n, "--repo", repo, "--json", "mergedAt,closedAt,commits"],
                               capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=30)
            moved = pr_moved_at(json.loads(p.stdout)) if p.returncode == 0 else False
        except (OSError, subprocess.TimeoutExpired, ValueError, KeyError, TypeError, AttributeError):
            moved = False
        if moved is False:
            ext["unknown"].append(f"PR state UNKNOWN ({ref})")
        elif moved and moved > since_ms:
            ext["pr_changed"] = ref
            return


def external_signals(tx, row, use_coord=True, use_gh=True):
    """The coord and PR signals for a row whose last prompt is /next-move, as
    the dict judge() reads; None for any other row. Every read that fails is
    named in ext["unknown"] and never stands in for "no gate" or "no change"."""
    if not tx or not tx.get("last_prompt") or not NEXT_MOVE_ANY.search((tx.get("last_prompt_text") or "").strip()):
        return None
    ext = {"unknown": []}
    sid = (row or {}).get("claudeSessionId")
    if use_coord and sid:
        try:
            gate_signals(sid, tx["last_prompt"], ext)
        except SignalUnknown as e:
            ext["unknown"].append(f"gates UNKNOWN ({e})")
    elif use_coord:
        ext["unknown"].append("gates UNKNOWN (no Claude session id)")
    else:
        ext["unknown"].append("gates UNKNOWN (--no-coord)")
    if use_gh and not ext.get("open_gate") and not (tx.get("work_tools_since_nudge") or 0):
        pr_signals(tx, max(tx["last_prompt"], tx.get("last_asst") or 0), ext)
    return ext


def row_facts(row, ready):
    row = row or {}
    rp = ready.get(row.get("claudeSessionId")) or {}
    # finishReason rides along so finish_state reads the reply as the close screen
    # does: an /unattended mark relaxes its wording (cfs.finish_hits).
    return {"finished": bool(row.get("finished")), "finishedAt": row.get("finishedAt"),
            "finishReason": row.get("finishReason"),
            "sessionStatus": rp.get("sessionStatus"), "sessionStatusSince": rp.get("sessionStatusSince")}


# ---------------------------------------------------------------- the runner's own list
# The verdicts that lead to typing into a pane, here or in triage-sessions.py,
# and STUCK, which asks the operator to look.
RUNNER_FIRST = {"STOPPED", "COMPLETE", "LIMITED", "STUCK"}


def runner_list():
    """What the runner says about its finished sessions (GET /sessions/closing)."""
    return runner_closing.closing(port=cfs.API.rsplit(":", 1)[1])


def runner_hold(listed, tid):
    """Why the runner's own list keeps a prompt out of tab `tid`, or None. A
    prompt there would reopen a session that the runner is about to close, or
    that the hourly job is to finish. A session its user keeps (Hands off), finished
    or not, gets no prompt from the product either. A finish that was taken back less than two
    hours ago is none of these yet: that session stopped early like any other."""
    if listed.state != runner_closing.ANSWERED:
        return None
    kept = listed.value.keeps(terminal_id=tid)
    if kept:
        return cfs.coded("held.runner_decides", f"the runner leaves this tab alone: {kept}")
    s = next((s for s in listed.value.sessions if s.terminal_id == tid), None)
    if s is not None and s.kept:
        return cfs.coded("held.runner_decides", f"the runner leaves this tab alone: {runner_closing.say(s.reason)}")
    if s is None or s.decision not in ("close", "wait", "list"):
        return None
    if s.decision == "wait" and s.held_by() == {"finish_taken_back"}:
        return None
    what = {"close": "closes this tab next", "wait": "closes this tab once nothing holds it",
            "list": "has listed this tab for the hourly job"}[s.decision]
    return cfs.coded("held.runner_decides", f"the runner {what}" + (f": {runner_closing.say(s.reason)}" if s.reason else ""))


def runner_refusal(tid):
    """Why nothing may be typed into tab `tid` now, as the runner's own list says
    right before it is typed, or None."""
    listed = runner_list()
    if listed.state == runner_closing.UNREAD:
        return f"the runner's list of finished sessions could not be read ({listed.why})"
    return runner_hold(listed, tid)


# ---------------------------------------------------------------- screening
def screen(idle_min, only, cooldown_h, include_complete, use_coord=True, use_gh=True):
    res, warnings, ready_err = cfs.screen_all(idle_min, only)
    rows = cfs.open_rows()
    listed = runner_list()
    if listed.state == runner_closing.UNREAD:
        warnings = warnings + ["the runner's own list of finished sessions could not be read, so a row below may be one "
                               f"that it is about to close ({listed.why})"]
    now = time.time() * 1000
    for r in res:
        row = rows.get(r["terminalId"])
        tx = cfs.transcript_facts(row) if row and r["verdict"] in STOPPED_FROM | {"LIMITED"} else None
        facts = dict(row_facts(row, {}), sessionStatus=r.get("sessionStatus"),
                     sessionStatusSince=r.get("sessionStatusSince"))
        ext = external_signals(tx, row, use_coord, use_gh) if r["verdict"] in STOPPED_FROM else None
        r["screen"] = r["verdict"]
        # Measured on every row, not just the stopped ones judge() reads: a
        # session a nudge put to work reads BUSY, and a rate over only the
        # sessions that stopped again reads low. 260 transcripts took 6 s.
        ptx = tx if tx is not None else progress_tx(row)
        r["progress_since_nudge"] = progress_since_nudge(ptx)
        r["nudge_measured_at"] = nudge_measured_at(ptx, r["progress_since_nudge"])
        r["verdict"], r["reasons"] = judge(r["verdict"], r["reasons"], facts, tx, now, cooldown_h,
                                           include_complete, ext)
        if listed.state == runner_closing.ANSWERED:
            r["reason_code"] = None  # it names a rule of the older closer, which decides nothing here
            hold = runner_hold(listed, r["terminalId"])
            if hold and r["verdict"] in RUNNER_FIRST:
                r["verdict"], r["reasons"] = "HELD", [hold] + r["reasons"]
    return res, warnings, ready_err


# Every verdict judge() can return: its own, and each close-screen verdict it
# passes through (cfs.VERDICTS outside STOPPED_FROM). The selftest checks this
# against both, so a verdict with no report row fails CI, not print_report.
ORDER = ["STOPPED", "COMPLETE", "NO-TASK", "HELD", "STUCK", "LIMITED", "BUSY", "FINISHED", "EXITED-FINISHED",
         "CUSTODY", "EXITED", "UNKNOWN", "SHELL", "SELF"]


def print_report(res, warnings):
    for w in warnings:
        print("WARNING: " + w)
    res = sorted(res, key=lambda r: (ORDER.index(r["verdict"]), r["tab"], r["name"]))
    counts = {v: sum(r["verdict"] == v for r in res) for v in ORDER}
    print("verdicts: " + ", ".join(f"{v}={n}" for v, n in counts.items() if n))
    cur = None
    for r in res:
        if r["verdict"] != cur:
            cur = r["verdict"]
            print(f"\n== {cur}")
        screen_v = f"[{r['screen']}] " if r["screen"] != r["verdict"] else ""
        print(f"  {r['terminalId'][:8]}  {r['tab']:<14.14}  {r['account']:<13.13}  {r['name'][:60]}")
        print(f"            - {screen_v}{cfs.fit_reasons(r['reasons'], 200 - len(screen_v))}")


def offset_of(path):
    """The transcript's size now, or None: the read-back reads only what is
    written after it."""
    try:
        return os.path.getsize(path)
    except (OSError, TypeError):
        return None


def ran_since(path, offset, since_ms):
    """True when a /next-move slash command was recorded at or after byte
    `offset` and time `since_ms`. Reading from the offset rather than a fixed
    tail matters: right after the command record, Claude Code writes the
    command's whole expanded body as one meta record, and /next-move's body
    alone is larger than any sensible tail window."""
    try:
        with open(path, "rb") as f:
            f.seek(offset)
            lines = f.read().decode(errors="replace").splitlines()
    except (OSError, TypeError, ValueError):
        return False
    for line in lines:
        try:
            e = json.loads(line)
        except ValueError:
            continue  # a line the offset cut, or one still being written
        if e.get("type") != "user" or e.get("isMeta") or not isinstance(e.get("message"), dict):
            continue
        c = e["message"].get("content")
        text = c if isinstance(c, str) else " ".join(
            b.get("text", "") for b in c or [] if isinstance(b, dict) and b.get("type") == "text")
        try:
            at = cfs.ms(e["timestamp"]) if e.get("timestamp") else None
        except ValueError:
            continue
        # Only a record that IS the command: a notification or reminder quoting it does not count.
        if at and at >= since_ms and text.lstrip().startswith(("<command-message>", "<command-name>")) \
                and NEXT_MOVE_RAN.search(text):
            return True
    return False


def nudge_one(tid, idle_min, cooldown_h, own, include_complete, use_coord=True, use_gh=True):
    """Re-screen, then submit /next-move, then read it back.
    Returns (ok, sent, msg); `sent` is True once the POST has gone out."""
    t = next((x for x in cfs.terminals() if x["id"] == tid), None)
    if t is None:
        return False, False, "terminal no longer listed"
    ready, err = cfs.readiness()
    if err:
        return False, False, f"readiness unreadable at re-screen ({err[:80]})"
    row = cfs.open_rows().get(tid)
    verdict, why = cfs.classify(t, row, cfs.proc_table(), idle_min, own, ready)
    tx = cfs.transcript_facts(row) if row else None
    ext = external_signals(tx, row, use_coord, use_gh) if verdict in STOPPED_FROM else None
    verdict, why = judge(verdict, why, row_facts(row, ready), tx, time.time() * 1000, cooldown_h,
                         include_complete, ext)
    if verdict != "STOPPED":
        return False, False, f"re-screen now says {verdict}: {'; '.join(why)}"
    moving = cfs.output_moving(tid)
    if moving is not False:
        return False, False, "terminal output still moving" if moving else "terminal output could not be sampled"
    # A prepare can start after the screen. This read can take seconds, so it
    # comes before the prompt look below, which must stay the last thing here.
    prep, prep_text = cfs.prepare_status()
    if prep != "clear":
        return False, False, f"re-screen: {prep_text}"
    refused = runner_refusal(tid)
    if refused:
        return False, False, f"re-screen: {refused}"
    # The route pastes onto whatever the input box holds and presses Enter, so
    # the last thing before the POST is one more look at the prompt itself:
    # a draft typed during the re-screen must not ride along.
    raw = cfs.raw_tail(tid)
    # An open usage-limit menu takes the Enter as a choice, and prompt_state does
    # not count text drawn dim (a suggestion is dim), so a menu whose option label
    # is dim reads as an empty prompt there: an open menu refuses the send by
    # itself, from this same final look (as triage-sessions.py's ready_to_type).
    if raw is not None and cfs.limit_menu_open(cfs.ANSI_RE.sub("", raw)):
        return False, False, "Claude's usage-limit menu is open just before the send, so nothing is typed into it"
    # Same width the screen passes: on Windows the replay must auto-wrap at the
    # pane's columns, or the cursor lands off the prompt row and reads as a draft.
    state, typed = cfs.prompt_state(raw, cols=cfs.wrap_cols(t)) if raw is not None else ("unknown", "screen unreadable")
    if state != "empty":
        return False, False, f"input prompt not empty just before the send ({state}: {str(typed)[:50]!r})"
    path = (tx or {}).get("path")
    offset = offset_of(path)
    sent_ms = time.time() * 1000
    url = f"{cfs.API}/terminals/{tid}/submit-prompt"
    # What the runner says it wrote. Each field is read through the envelope
    # helper, so a reply without it is UNKNOWN (None), never a silent False.
    submitted = sanitized = None
    try:
        req = urllib.request.Request(url, method="POST", data=json.dumps({"message": PROMPT}).encode(),
                                     headers={"Content-Type": "application/json"})
        env = cfs.load(urllib.request.urlopen(req, timeout=60).read(), door="POST /terminals/{id}/submit-prompt",
                       source=url)
        reply = "reply read"
        for key in ("data.submitted", "data.sanitized"):
            try:
                value = env.require_key(key)[0]
            except cfs.EnvelopeUnknown:
                reply = f"reply has no {key}"
                continue
            if key == "data.submitted":
                submitted = value
            else:
                sanitized = value
    except urllib.error.HTTPError as e:
        try:  # a refused POST's body can be cut short: that must not end the pass
            body_text = e.read()[:200]
        except Exception:  # noqa: BLE001 - IncompleteRead, timeout, reset: the refusal itself is the fact
            body_text = b""
        # the literal prefix is SUBMIT_REFUSED: nudge_outcome classifies on it
        return False, False, f"submit-prompt answered {e.code}: {body_text!r}"
    except Exception as e:  # the runner may have typed it anyway: the read-back decides
        reply = f"{type(e).__name__}: {e}"
    if sanitized:
        return False, True, "submit-prompt reports the message was altered on the way to the PTY; not verified"
    for _ in range(15):
        time.sleep(2)
        if offset is not None and ran_since(path, offset, sent_ms - 1000):
            return True, True, "submitted; read back: the transcript recorded the /next-move command"
    sent = "submitted" if submitted else f"submit unconfirmed ({reply})"[:120]
    return False, True, f"{sent}; read back: no /next-move command in the transcript after 30s"


# ---------------------------------------------------------------- selftest
def selftest_prepare():
    """The restart prepare's hold: the verdict table, then main() and nudge_one()
    driven with every door stubbed, nudge_one itself raising in the main() arms,
    so a run cannot type into a pane. Returns failure strings."""
    import contextlib
    import io
    import http.server
    import threading
    bad = []
    # prepare_status itself: every way the read can fail is unknown, and never raises.
    bodies = {"/torn": (b'{"a"', 100), "/deep": (b"[" * 200000, None), "/junk": (b"not json", None)}
    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200)
            self.send_header("Content-Length", str(served[1] or len(served[0])))
            self.end_headers()
            self.wfile.write(served[0])
            self.close_connection = True
        def log_message(self, *a):
            pass
    server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    saved_api = cfs.API
    try:
        cfs.API = "http://127.0.0.1:9"  # nothing listens here
        if cfs.prepare_status()[0] != "unknown":
            bad.append(f"prepare_status on a closed port: {cfs.prepare_status()}")
        cfs.API = f"http://127.0.0.1:{server.server_address[1]}"
        for name, served in bodies.items():
            try:
                got = cfs.prepare_status()
            except Exception as e:
                got = ("raised", repr(e)[:80])
            if got[0] != "unknown":
                bad.append(f"prepare_status on a {name} body: {got}")
        served = (b'{"restart_prep": {"state": "ready", "prepare_id": "abcdef012345"}}', None)
        if cfs.prepare_status()[0] != "held":
            bad.append("prepare_status does not read a served block")
    finally:
        cfs.API = saved_api
        server.shutdown()
        server.server_close()
    verdicts = [
        ({"safe_to_restart": True}, "clear"),            # no restart_prep field: every build from main until runner#2796
        ({"restart_prep": None}, "clear"),
        ({"restart_prep": {"state": "done"}}, "clear"),
        ({"restart_prep": {"state": "cancelled"}}, "clear"),
        ({"restart_prep": {"state": "restoring"}}, "clear"),
        ({"restart_prep": {"state": "preparing", "prepare_id": "abcdef012345"}}, "held"),
        ({"restart_prep": {"state": "ready"}}, "held"),
        ({"restart_prep": {"state": "new-word"}}, "unknown"),
        ({"restart_prep": {}}, "unknown"),
        ({"restart_prep": "ready"}, "unknown"),
        (["not an object"], "unknown"),
    ]
    for body, want in verdicts:
        got, text = cfs.prepare_verdict(body)
        if got != want or (want != "clear") != bool(text):
            bad.append(f"prepare_verdict({body!r}) = {got!r} {text!r}, want {want!r}")
    if "abcdef01," not in cfs.prepare_verdict(verdicts[5][0])[1]:
        bad.append("prepare_verdict does not name the prepare it is holding for")

    stopped = {"terminalId": "t1", "verdict": "STOPPED", "tab": "x", "account": "a", "name": "n", "reasons": []}
    me = sys.modules[__name__]
    saved = {k: getattr(me, k) for k in ("screen", "nudge_one", "print_report")}
    saved_cfs = {k: getattr(cfs, k) for k in ("prepare_status", "terminals", "readiness", "open_rows", "classify",
                                              "proc_table", "transcript_facts", "output_moving", "raw_tail")}
    saved_me2 = {k: getattr(me, k) for k in ("judge", "external_signals", "row_facts")}
    saved_argv = sys.argv
    sent = []
    def fake_nudge(tid, *a):
        sent.append(tid)
        return True, True, "stubbed"
    try:
        me.screen = lambda *a: ([stopped], [], None)
        me.nudge_one = fake_nudge
        me.print_report = lambda *a: None
        for state, want_rc, want_sent, label in (
                (("held", "held text"), 0, [], "a prepare in force"),
                (("unknown", "unknown text"), 3, [], "an unreadable prepare"),
                (("clear", ""), 0, ["t1"], "no prepare")):
            sent.clear()
            cfs.prepare_status = lambda state=state: state
            sys.argv = ["nudge-stopped-sessions.py", "--send"]
            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                rc = main()
            if rc != want_rc or sent != want_sent:
                bad.append(f"main --send under {label}: rc {rc}, sent {sent}; want rc {want_rc}, sent {want_sent}")
        # The re-screen: a prepare that started after the screen stops the send
        # before the final prompt look, and so before the POST.
        cfs.terminals = lambda: [{"id": "t1"}]
        cfs.readiness = lambda: ({}, None)
        cfs.open_rows = lambda: {"t1": {}}
        cfs.classify = lambda *a: ("ACTIVE", [])
        cfs.proc_table = lambda: {}
        cfs.transcript_facts = lambda row: None
        me.external_signals = lambda *a: None
        me.row_facts = lambda *a: {}
        me.judge = lambda *a: ("STOPPED", [])
        cfs.output_moving = lambda tid: False
        def tail(tid):
            raise AssertionError("the final prompt look reached under a held prepare")
        cfs.raw_tail = tail
        me.nudge_one = saved["nudge_one"]
        cfs.prepare_status = lambda: ("held", "held text")
        got = me.nudge_one("t1", 0, 48, "", False, False, False)
        if got[:2] != (False, False) or "held text" not in got[2]:
            bad.append(f"nudge_one under a prepare started after the screen: {got}")
    finally:
        sys.argv = saved_argv
        for k, v in {**saved, **saved_me2}.items():
            setattr(me, k, v)
        for k, v in saved_cfs.items():
            setattr(cfs, k, v)
    return bad


def roster_selftest():
    """The verdict roster (plan Phase 2, D1): ORDER holds exactly what judge() can
    return - its own verdicts, read from judge, finished_hold and nudge_hold, and
    each close-screen verdict (cfs.VERDICTS) it passes through - and print_report
    survives a row of each. A FOOTER-FINISHED row once raised ValueError there and
    ended the report, and with it the send. Returns (failures, checks)."""
    import contextlib
    import io
    bad = []
    want = cfs.returned_verdicts(judge, finished_hold, nudge_hold) | (set(cfs.VERDICTS) - STOPPED_FROM)
    for what, extra in (("ORDER has no report row for", want - set(ORDER)),
                        ("ORDER names a verdict judge() never returns", set(ORDER) - want)):
        if extra:
            bad.append(f"verdict roster: {what}: {sorted(extra)}")

    def report(rows):
        try:
            with contextlib.redirect_stdout(io.StringIO()):
                print_report([dict({"reasons": [], "name": "", "tab": "", "account": ""}, **r) for r in rows], [])
        except ValueError as e:
            return repr(e)
        return None
    every = [{"terminalId": f"t{i:07d}", "verdict": v, "screen": v} for i, v in enumerate(sorted(want))]
    if report(every):
        bad.append(f"print_report over every verdict judge() returns raised {report(every)}")
    # The D1 row itself: the close screen's FOOTER-FINISHED, judged, then reported.
    v, why = judge("FOOTER-FINISHED", ["footer final state, no marker: 'x'"], {}, None, 0, None)
    err = report([{"terminalId": "t0000001", "verdict": v, "screen": "FOOTER-FINISHED", "reasons": why}])
    if err:
        bad.append(f"print_report over a FOOTER-FINISHED row ({v}) raised {err}")
    # A finish_stranded code (plan 2026-11-07-triage-sessions-ten-gaps-from-an-every-page-act-run Phase 2) rides
    # through screen(): the close screen's reason_code stays on the row judge() re-verdicts, and the coded line
    # stays in its reasons, so triage-sessions.py can list a coded HELD row for the operator.
    now = time.time() * 1000
    coded = {"terminalId": "t1234567", "verdict": "REVIVED", "tab": "x", "account": "a", "name": "n",
             "reasons": ["coord finished 1h ago, then prompted 1h ago, inside that stamp's 1 s band: 'x'",
                         "finish_stranded.in_band: a turn inside coord's 1 s stamp band"],
             "reason_code": "finish_stranded.in_band", "finishedAt": None,
             "sessionStatus": "finished", "sessionStatusSince": int(now - 3600000)}
    tx = {"final_text": "Done.", "final_text_at": now - 3500000, "last_prompt": now - 3600000 - 500,
          "last_prompt_text": "x", "last_asst": now - 3500000, "last_activity": now - 3500000, "pending_tool": False,
          "last_turn_open": now - 3600000 - 500, "last_turn_open_text": "x", "task_prompts": 1}
    saved = {k: getattr(cfs, k) for k in ("screen_all", "open_rows", "transcript_facts")}
    try:
        cfs.screen_all = lambda idle, only: ([dict(coded)], [], None)
        cfs.open_rows = lambda: {"t1234567": {"claudeSessionId": "s"}}
        cfs.transcript_facts = lambda row: dict(tx)
        got = screen(15, None, 48, False, use_coord=False, use_gh=False)[0][0]
    finally:
        for k, v_ in saved.items():
            setattr(cfs, k, v_)
    if got["verdict"] != "HELD" or got.get("reason_code") != "finish_stranded.in_band" \
            or not any(w.startswith("finish_stranded.in_band: ") for w in got["reasons"]):
        bad.append(f"a finish_stranded row lost its code through screen(): {got}")
    return bad, 5


def runner_list_selftest():
    """The runner's own list goes before this screen's verdicts: which of its rows
    hold a tab, what screen() makes of one, and that nudge_one() asks again before
    it types. Every read is stubbed. Returns (failures, checks)."""
    me = sys.modules[__name__]
    bad = []
    rc = runner_closing

    def listed(**row):
        data = {"sessions": [{"terminalId": "t1", "decision": "list", "reasons": [], **row}]}
        return rc.Answer(rc.ANSWERED, value=rc.parse_closing(data))

    def unfinished(tid, known):
        data = {"sessions": [], "handsOff": [{"terminalId": tid, "claudeSessionId": "s", "known": known}]}
        return rc.Answer(rc.ANSWERED, value=rc.parse_closing(data))
    older, unread = rc.Answer(rc.OLDER, why="no such route"), rc.Answer(rc.UNREAD, why="HTTP 500")
    taken_back = {"reason": "finish_taken_back", "reasons": ["finish_taken_back"]}
    cases = [
        ("close", listed(decision="close"), "closes this tab next"),
        ("the quiet time", listed(decision="wait"), "closes this tab once nothing holds it"),
        ("a wait", listed(decision="wait", reason="wake_up_pending", reasons=["wake_up_pending"]), "a wake-up"),
        ("listed", listed(reason="own_unsaved_work", reasons=["own_unsaved_work"]), "listed this tab for the hourly job"),
        ("taken back, on the list", listed(**taken_back), "it went on working after it reported finished"),
        ("taken back, not yet on the list", listed(decision="wait", **taken_back), None),
        ("another session runs there", listed(decision="elsewhere"), None),
        ("its user keeps it", listed(decision="elsewhere", reason="overlord_exempt", reasons=["overlord_exempt"]),
         "leaves this tab alone"),
        ("its user keeps it, and it has not finished", unfinished("t1", True), "leaves this tab alone"),
        ("not known whether its user keeps it", unfinished("t1", False), "cannot read whether"),
        ("another tab is kept", unfinished("t2", True), None),
        ("a decision nobody knows", listed(decision="ponder"), None),
        ("another tab", listed(terminalId="t2"), None),
        ("an older runner", older, None),
        ("no answer", unread, None),
    ]
    for label, answer, want in cases:
        got = runner_hold(answer, "t1")
        if (got is None) != (want is None) or (want and want not in got):
            bad.append(f"runner_hold on {label}: {got!r}, want {want!r}")

    ago = time.time() * 1000 - 7200000
    tx = {"final_text": "Next I will push.", "final_text_at": ago, "last_prompt": ago, "last_prompt_text": "x",
          "last_asst": ago, "last_activity": ago, "pending_tool": False, "last_turn_open": ago,
          "last_turn_open_text": "x", "task_prompts": 1}
    row = {"terminalId": "t1", "verdict": "ACTIVE", "tab": "x", "account": "a", "name": "n", "reasons": ["why"],
           "reason_code": "finish_stranded.in_band", "finishedAt": None, "sessionStatus": None, "sessionStatusSince": None}
    stubs = {"screen_all": lambda idle, only: ([dict(row)], [], None), "open_rows": lambda: {"t1": {}},
             "transcript_facts": lambda _row: dict(tx), "terminals": lambda: [{"id": "t1"}],
             "readiness": lambda: ({}, None), "classify": lambda *a: ("ACTIVE", []), "proc_table": dict,
             "output_moving": lambda tid: False, "prepare_status": lambda: ("clear", ""), "raw_tail": lambda tid: None}
    saved, saved_list = {k: getattr(cfs, k) for k in stubs}, me.runner_list
    try:
        for k, v in stubs.items():
            setattr(cfs, k, v)
        code = row["reason_code"]
        for label, answer, want, warned, skipped in (
                ("a listed session", listed(reason="exit_stuck"), ("HELD", None), 0, "listed this tab for the hourly job"),
                ("a list without it", listed(terminalId="t2"), ("STOPPED", None), 0, "screen unreadable"),
                ("an older runner", older, ("STOPPED", code), 0, "screen unreadable"),
                ("an unread list", unread, ("STOPPED", code), 1, "could not be read (HTTP 500)")):
            me.runner_list = lambda answer=answer: answer
            res, warnings, _ = screen(15, None, 48, False, use_coord=False, use_gh=False)
            if (res[0]["verdict"], res[0]["reason_code"]) != want or len(warnings) != warned or "why" not in res[0]["reasons"]:
                bad.append(f"screen() with {label}: {res[0]}, {warnings}")
            # raw_tail answers nothing, so a nudge that gets past the list stops at the unreadable screen.
            got = nudge_one("t1", 15, 48, "", False, False, False)
            if got[:2] != (False, False) or skipped not in got[2]:
                bad.append(f"nudge_one with {label}: {got}")
    finally:
        me.runner_list = saved_list
        for k, v in saved.items():
            setattr(cfs, k, v)
    return bad, len(cases) + 8


def cross_screen_selftest():
    """Both screens take one verdict from cfs.finish_state (second-round pre-PR
    review): a runner mark, a prompt after it, and coord's finished with no
    usable time is `revived` there, so the close screen (cfs.classify) reads
    REVIVED and never closes it, and this screen nudges it (judge -> STOPPED,
    status_hold holds nothing). Every runner read is stubbed. Returns
    (failures, checks)."""
    bad = []
    now = time.time() * 1000
    m = 60000
    lp = int(now - 62 * m)
    tx = {"final_text": "PR #3 landed.\n\nSAFE TO CLOSE", "final_text_at": now - 60 * m, "last_prompt": lp,
          "last_prompt_text": "fix the bug", "last_asst": now - 60 * m, "last_activity": now - 60 * m,
          "pending_tool": False, "last_turn_open": lp, "last_turn_open_text": "fix the bug", "task_prompts": 1,
          "cwd": cfs.LINKED_CWD}
    reg = {"claudeSessionId": "s1", "finished": True, "finishedAt": int(now - 90 * m)}
    ready = {"s1": {"sessionStatus": "finished"}}
    stubs = {"proc_facts": lambda table, pid, windows=None: ([11], [], []),
             "live_session_ids": lambda claudes: {"s1"}, "raw_tail": lambda tid, chars=30000: "screen",
             "running_evidence": lambda text: None, "prompt_state": lambda raw, *, cols: ("empty", ""),
             "wrap_cols": lambda term, windows=None: None, "transcript_facts": lambda row: dict(tx),
             "git_rev_parse_dirs": cfs.fake_git_dirs}
    saved = {k: getattr(cfs, k) for k in stubs}
    try:
        for k, v in stubs.items():
            setattr(cfs, k, v)
        verdict, why = cfs.classify({"id": "t1", "isAlive": True, "pid": 10}, reg, {10: (1, ["bash"])}, 15, "", ready)
    finally:
        for k, v in saved.items():
            setattr(cfs, k, v)
    facts = row_facts(reg, ready)
    fs = cfs.finish_state(facts, facts, tx, now, cfs.finish_hits(facts, facts, tx, now))
    judged, reasons = judge(verdict, why, facts, tx, now, None)
    if verdict != "REVIVED" or verdict in cfs.CLOSABLE or "reopened after its runner finish mark" not in "; ".join(why):
        bad.append(f"cross-screen: close reads {verdict} {why}; want REVIVED (never closed)")
    if fs is None or fs.state != "revived":
        bad.append(f"cross-screen: finish_state = {fs}; want revived")
    if judged != "STOPPED" or status_hold(facts, tx, now, BACKSTOP_H) is not None:
        bad.append(f"cross-screen: nudge reads {judged} {reasons}; want STOPPED, no hold")
    # A runner mark with no usable finishedAt beside coord's untimed finished, and a closeout reply: no time
    # dates anything, so finish_state returns unconfirmed tagged untimed_mark; close never closes it and
    # nudge holds it.
    reg2 = {"claudeSessionId": "s1", "finished": True, "finishedAt": None}
    saved = {k: getattr(cfs, k) for k in stubs}
    try:
        for k, v in stubs.items():
            setattr(cfs, k, v)
        verdict2, why2 = cfs.classify({"id": "t1", "isAlive": True, "pid": 10}, reg2, {10: (1, ["bash"])}, 15, "",
                                      ready)
    finally:
        for k, v in saved.items():
            setattr(cfs, k, v)
    facts2 = row_facts(reg2, ready)
    fs2 = cfs.finish_state(facts2, facts2, tx, now, cfs.finish_hits(facts2, facts2, tx, now))
    held2 = status_hold(facts2, tx, now, BACKSTOP_H)
    if verdict2 != "UNKNOWN" or "no usable time" not in "; ".join(why2) or fs2 is None or (fs2.state, fs2.rule) != ("unconfirmed", "untimed_mark") \
            or not held2 or held2[0] != "HELD":
        bad.append(f"cross-screen, untimed mark: close reads {verdict2} {why2}, finish_state {fs2}, nudge hold "
                   f"{held2}; want UNKNOWN (no usable time), unconfirmed/untimed_mark, HELD")
    # A reply that says work remains contradicts a finish whatever time the finish carries, so neither untimed
    # shape above may sit between the screens when the message is that reply: finish_state returns
    # contradicted/phrase_veto, the close screen reads CONTRADICTED (the owner /next-move takes), and this screen
    # nudges it with no hold. Before the change the close screen read ACTIVE and this one held it.
    tx3 = dict(tx, final_text="The deploy is still running; I'll check it in an hour.")
    stubs3 = dict(stubs, transcript_facts=lambda row: dict(tx3))
    for label, regx in (("coord-only finish", {"claudeSessionId": "s1"}),
                        ("untimed runner mark", {"claudeSessionId": "s1", "finished": True, "finishedAt": None})):
        saved = {k: getattr(cfs, k) for k in stubs3}
        try:
            for k, v in stubs3.items():
                setattr(cfs, k, v)
            verdict3, why3 = cfs.classify({"id": "t1", "isAlive": True, "pid": 10}, regx, {10: (1, ["bash"])}, 15, "",
                                          ready)
        finally:
            for k, v in saved.items():
                setattr(cfs, k, v)
        facts3 = row_facts(regx, ready)
        fs3 = cfs.finish_state(facts3, facts3, tx3, now, cfs.finish_hits(facts3, facts3, tx3, now))
        judged3, reasons3 = judge(verdict3, why3, facts3, tx3, now, None)
        if (verdict3 != "CONTRADICTED" or verdict3 in cfs.CLOSABLE or "says work remains" not in "; ".join(why3)
                or fs3 is None or (fs3.state, fs3.rule) != ("contradicted", "phrase_veto")
                or judged3 != "STOPPED" or status_hold(facts3, tx3, now, BACKSTOP_H) is not None):
            bad.append(f"cross-screen, {label} beside a reply that says work remains: close reads {verdict3} {why3}, "
                       f"finish_state {fs3}, nudge {judged3} {reasons3}; want CONTRADICTED, contradicted/phrase_veto, "
                       "STOPPED with no hold")
    return bad, 6


def stop_hook_selftest():
    """Plan 2026-11-20-triage-sessions-stop-hook-continuation-reads-as-a-revival
    Phase 1: a session coord finished at 30 s whose only later record is its
    finishing turn's meta `Stop hook feedback:` continuation (close-screen cell
    1, cfs.stop_hook_transcript) is never STOPPED. (a) end to end: the close
    screen's own verdict through judge reads FINISHED (a linked worktree) or
    CUSTODY (no repository), which judge passes through. (b) a stale ACTIVE
    close verdict for the same facts is HELD, `no prompt since`. A genuine
    wake after the continuation (cell 3) still reads STOPPED. Every runner read
    but the transcript is stubbed. Returns (failures, checks, judge-hold pins)."""
    import tempfile
    bad, checks, pins = [], 0, 0
    t0 = cfs.T0_CELLS

    def rec(kind, sec, content, **kw):
        stamp = dt.datetime.fromtimestamp((t0 + sec * 1000) / 1000, dt.timezone.utc).isoformat()
        msg = {"role": kind, "content": content}
        if "stop" in kw:
            msg["stop_reason"] = kw.pop("stop")
        return dict({"type": kind, "timestamp": stamp, "message": msg}, **kw)

    def said(sec, stop="end_turn"):
        return rec("assistant", sec, [{"type": "text", "text": "ok"}], stop=stop)
    tool = [{"type": "tool_use", "id": "u1", "name": "Bash", "input": {"command": "ls"}}]
    result = [{"type": "tool_result", "tool_use_id": "u1", "content": "x"}]
    wake = "<task-notification><task-id>b1</task-id> background build finished"
    reg = {"claudeSessionId": "s1"}
    ready = {"s1": {"sessionStatus": "finished", "sessionStatusSince": t0 + 30 * 1000}}
    facts = row_facts(reg, ready)
    now = time.time() * 1000
    with tempfile.TemporaryDirectory() as d:
        os.makedirs(os.path.join(d, "projects", "x"))
        for cell, cwd, want_close, want_nudge in ((1, cfs.LINKED_CWD, "FINISHED", "FINISHED"),
                                                 (1, "/w/no-repo", "CUSTODY", "CUSTODY"),
                                                 (3, cfs.LINKED_CWD, "REVIVED", "STOPPED")):
            recs = [dict(r, cwd=cwd) if r.get("type") == "user" else r
                    for r in cfs.stop_hook_transcript(rec, said, tool, result, wake, cell)]
            with open(os.path.join(d, "projects", "x", "s.jsonl"), "w", encoding="utf-8") as fh:
                fh.write("".join(json.dumps(r) + "\n" for r in recs))
            tx = cfs.transcript_facts({"configDir": d, "claudeSessionId": "s"})
            stubs = {"proc_facts": lambda table, pid, windows=None: ([11], [], []),
                     "live_session_ids": lambda claudes: {"s1"}, "raw_tail": lambda tid, chars=30000: "screen",
                     "running_evidence": lambda text: None, "prompt_state": lambda raw, *, cols: ("empty", ""),
                     "wrap_cols": lambda term, windows=None: None, "transcript_facts": lambda row, tx=tx: dict(tx),
                     "git_rev_parse_dirs": cfs.fake_git_dirs}
            saved = {k: getattr(cfs, k) for k in stubs}
            try:
                for k, v in stubs.items():
                    setattr(cfs, k, v)
                verdict, why = cfs.classify({"id": "t1", "isAlive": True, "pid": 10}, reg, {10: (1, ["bash"])}, 15,
                                            "", ready)
            finally:
                for k, v in saved.items():
                    setattr(cfs, k, v)
            judged, reasons = judge(verdict, why, facts, tx, now, None)
            checks += 1
            if (verdict, judged) != (want_close, want_nudge):
                bad.append(f"stop-hook cell {cell} ({cwd}): close reads {verdict} {why}, nudge {judged} {reasons}; "
                           f"want {want_close}, then {want_nudge}")
            if cell == 1:
                # (b) a close verdict read before the finish (ACTIVE) is held by the finish rule. It pins judge's
                # existing hold, not the reader, so its facts are the case 1 facts as the reader should state
                # them (the newest turn opener is the prompt), and it passes before the reader fix and after it.
                tx_b = dict(tx, last_turn_open=tx["last_prompt"], last_turn_open_text=tx["last_prompt_text"],
                            last_turn_open_class="prompt")
                judged_b, reasons_b = judge("ACTIVE", [], facts, tx_b, now, None)
                pins += 1
                if judged_b != "HELD" or "no prompt since" not in "; ".join(reasons_b):
                    bad.append(f"stop-hook cell 1 ({cwd}) from a stale ACTIVE verdict: nudge {judged_b} "
                               f"{reasons_b}; want HELD, no prompt since")
    return bad, checks, pins


def trusted_finish_selftest():
    """Both screens hand cfs.finish_state the same inputs (pre-PR review of the
    triage ten-gaps branch): a runner mark /unattended set ("unattended: ...")
    relaxes the final reply's wording on the close screen (cfs.reply_reading),
    and nudge reads that row's finish the same way, through row_facts'
    finishReason and cfs.finish_hits. Literal fixture. Returns (failures, checks)."""
    bad = []
    now = time.time() * 1000
    m = 60000
    lp = int(now - 62 * m)
    tx = {"final_text": "PR #3 is pushed; its checks are still running and a gate watches the merge.\n"
                        "- Whether coord can auto-close this session is UNKNOWN: the obligations check timed out."
                        "\n\nSAFE TO CLOSE \u2014 1 tree checked, nothing only on disk; hand-off declared for 1.",
          "final_text_at": now - 60 * m, "last_prompt": lp, "last_prompt_text": "fix the bug",
          "last_asst": now - 60 * m, "last_activity": now - 60 * m, "pending_tool": False,
          "last_turn_open": lp, "last_turn_open_text": "fix the bug", "task_prompts": 1}
    row = {"claudeSessionId": "s", "finished": True, "finishedAt": int(now - 61 * m),
           "finishReason": "unattended: 3 units, all landed or watched"}
    for rp in ({"sessionStatus": "finished"}, {"sessionStatus": "finished", "sessionStatusSince": int(now - 61 * m)}):
        facts = row_facts(row, {"s": rp})
        close = cfs.finish_state(row, rp, tx, now, cfs.finish_hits(row, rp, tx, now))
        nudge = cfs.finish_state(facts, facts, tx, now, cfs.finish_hits(facts, facts, tx, now))
        if facts.get("finishReason") != row["finishReason"]:
            bad.append(f"row_facts dropped finishReason: {facts}")
        if close is None or nudge is None or close.state != "finished" or (close.state, close.at, close.by) != (
                nudge.state, nudge.at, nudge.by):
            bad.append(f"trusted /unattended row, {rp}: close {close}, nudge {nudge}; want both finished")
        held = status_hold(facts, tx, now, BACKSTOP_H)
        if not held or held[0] != "HELD":
            bad.append(f"trusted /unattended row, {rp}: status_hold = {held}; want HELD (a finished row)")
    # One clock: trust is judged against the caller's now_ms, not this box's. A coord stamp 60 s ahead of this
    # box is a usable time to a caller whose clock reads 2 min ahead, and unusable to this one.
    ahead = int(now + 60000)
    if (cfs.finish_since({"sessionStatusSince": ahead}, True, now + 120000) != ahead
            or cfs.finish_since({"sessionStatusSince": ahead}, True) is not None):
        bad.append("finish_since must judge coord's stamp against the caller's now_ms")
    return bad, 7


def report_fit_selftest():
    """print_report fits a row's reasons whole, the screen prefix counted in the width. Returns (bad, checks)."""
    import contextlib
    import io
    bad = []
    reasons = ["marked finished, but 1 tool shell(s) running under claude (Bash/Monitor/background task)",
               "last assistant turn has a tool call with no result", "8 stray wait loop(s) " + "x" * 60,
               "last turn activity 1m ago (< 15m idle floor)"]
    row = {"terminalId": "t0000001", "tab": "t", "account": "a", "name": "n", "verdict": "BUSY",
           "screen": "FOOTER-FINISHED", "reasons": reasons}
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        print_report([row], [])
    line = next((l for l in out.getvalue().splitlines() if l.startswith("            - ")), "")
    if len(line) - len("            - ") > 200 or not line.endswith(" (+2 more)") or \
            "[FOOTER-FINISHED] marked finished, but 1 tool shell" not in line:
        bad.append(f"nudge print_report did not fit the reasons whole: {line!r}")
    return bad, 1


def menu_limit_selftest():
    """Plan 2026-11-12-a-limit-hit-by-a-background-subagent-shows-only-the-rate-limit-menu-so-the-pane-is-never-migrated
    (review round 3): a screen that ends on an open usage-limit menu goes to
    triage's limit step and is never typed into. A row whose transcript limit
    passed its reset 25 h ago, its menu still open, reads LIMITED on the close
    screen naming the menu (cfs.MENU_OPEN_LINE), and stays LIMITED here rather
    than STOPPED: over the measured menu, a raw menu with a plain option label,
    and one whose label is dim. Then nudge_one's final look refuses an open menu
    that prompt_state reads as an empty prompt (the dim label). Every runner read
    is stubbed and the API points nowhere, so nothing is typed. Returns
    (failures, checks)."""
    bad, checks = [], 0
    now = time.time() * 1000
    m = 60000
    tx = {"final_text": "You've hit your session limit \u00b7 resets 1am (UTC)", "final_text_at": now - 25 * 60 * m,
          "last_prompt": now - 26 * 60 * m, "last_prompt_text": "port phase 2", "last_asst": now - 25 * 60 * m,
          "last_activity": now - 25 * 60 * m, "pending_tool": False, "last_turn_open": now - 26 * 60 * m,
          "last_turn_open_text": "port phase 2", "cwd": cfs.LINKED_CWD, "task_prompts": 1}
    row = {"claudeSessionId": "s1"}
    for name, screen in (("the measured menu", cfs.LIMIT_MENU_SCREEN), ("the raw menu", cfs.LIMIT_MENU_RAW),
                         ("the raw menu with a dim option label", cfs.LIMIT_MENU_RAW_DIM)):
        checks += 1
        stubs = {"proc_facts": lambda table, pid, windows=None: ([11], [], []),
                 "live_session_ids": lambda claudes: {"s1"}, "raw_tail": lambda tid, chars=30000, s=screen: s,
                 "wrap_cols": lambda term, windows=None: None, "transcript_facts": lambda r: dict(tx),
                 "git_rev_parse_dirs": cfs.fake_git_dirs}
        saved = {k: getattr(cfs, k) for k in stubs}
        try:
            for k, v in stubs.items():
                setattr(cfs, k, v)
            verdict, why = cfs.classify({"id": "t1", "isAlive": True, "pid": 10}, row, {10: (1, ["bash"])}, 15, "",
                                        {})
        finally:
            for k, v in saved.items():
                setattr(cfs, k, v)
        judged, reasons = judge(verdict, why, row_facts(row, {}), dict(tx), now, 24)
        if (verdict, judged) != ("LIMITED", "LIMITED") or cfs.MENU_OPEN_LINE not in why:
            bad.append(f"an open menu, its transcript limit reset 25h ago, {name}: close reads {verdict} {why}, "
                       f"nudge reads {judged} {reasons}; want LIMITED naming the open menu, and kept LIMITED")
    # The holds come before the open-menu answer: a finished or waiting_human row whose screen
    # still ends on the menu is held, not left LIMITED for triage's limit step to type into.
    menu_why = [cfs.MENU_OPEN_LINE, "the final reply carries no limit message"]
    for name, facts in (("coord waiting_human", {"sessionStatus": "waiting_human"}),
                        ("a finish the close screen honours", {"finished": True, "finishedAt": now - 30 * m})):
        checks += 1
        judged, reasons = judge("LIMITED", list(menu_why), facts, dict(tx, last_prompt=now - 26 * 60 * m), now, 24)
        if judged != "HELD":
            bad.append(f"{name} with the menu open: judge = {judged} {reasons}; want HELD, not LIMITED")
    # nudge_one's final look over an open menu that prompt_state reads as an empty prompt.
    checks += 1
    me = sys.modules[__name__]
    saved_cfs = {k: getattr(cfs, k) for k in ("API", "terminals", "readiness", "open_rows", "classify", "proc_table",
                                              "transcript_facts", "output_moving", "prepare_status", "raw_tail")}
    saved_me = {k: getattr(me, k) for k in ("judge", "external_signals", "row_facts", "time")}

    class Clock:  # a send this check let through would read back on this clock, not 30 real seconds
        t = now / 1000

        def time(self):
            return self.t

        def sleep(self, s):
            self.t += s
    try:
        cfs.API = "http://127.0.0.1:9"  # nothing listens here: a POST let through reaches no runner
        cfs.terminals = lambda: [{"id": "t1"}]
        cfs.readiness = lambda: ({}, None)
        cfs.open_rows = lambda: {"t1": {}}
        cfs.classify = lambda *a: ("ACTIVE", [])
        cfs.proc_table = lambda: {}
        cfs.transcript_facts = lambda row: None
        cfs.output_moving = lambda tid: False
        cfs.prepare_status = lambda: ("clear", "")
        cfs.raw_tail = lambda tid, chars=30000: cfs.LIMIT_MENU_RAW_DIM
        me.external_signals = lambda *a: None
        me.row_facts = lambda *a: {}
        me.judge = lambda *a: ("STOPPED", [])
        me.time = Clock()
        got = nudge_one("t1", 0, 48, "", False, False, False)
    except Exception as e:  # a check that raises is a failure, never a crash of the selftest
        got = ("raised", type(e).__name__, str(e)[:120])
    finally:
        for k, v in saved_cfs.items():
            setattr(cfs, k, v)
        for k, v in saved_me.items():
            setattr(me, k, v)
    if got[:2] != (False, False) or "usage-limit menu is open" not in str(got[2]):
        bad.append(f"nudge_one's final look over an open menu with a dim option label: {got}; want refused, "
                   "nothing sent")
    return bad, checks
NUDGE_REASON_CODES = {
    "complete.unmarked", "contradicted.nudged_to_reconcile", "held.awaiting_gate", "held.class_b", "held.class_e",
    "held.coord_finished", "held.no_progress", "held.runner_decides", "held.runner_finished", "held.waiting_human",
    "limited.menu_open_left_to_triage", "limited.not_reset", "limited.reset_passed", "limited.reset_unreadable",
    "limited.transcript_unreadable", "no_task.builtin_only", "stopped.complete_include",
    "stopped.finish_in_reply_not_coord", "stopped.gate_closed", "stopped.hold_expired", "stopped.pr_changed",
    "stopped.progress_since_nudge", "stuck.no_progress_strikes",
}


# Which code each reason in the hold table must carry, so a swapped code fails.
HOLD_CODES = (("awaiting gate", "held.awaiting_gate"), ("class B", "held.class_b"), ("class E", "held.class_e"),
              ("nudges in a row", "stuck.no_progress_strikes"), ("recorded by the last /next-move went", "stopped.gate_closed"),
              ("changed since the last /next-move", "stopped.pr_changed"), ("hold expired", "stopped.hold_expired"),
              ("made no progress", "held.no_progress"), ("made progress", "stopped.progress_since_nudge"))


def selftest():
    global runner_list
    runner_list = lambda: runner_closing.Answer(runner_closing.OLDER, why="selftest")  # no case reads a real runner
    import tempfile
    bad = []
    berlin_1700 = dt.datetime(2026, 10, 18, 17, 0, tzinfo=dt.timezone(dt.timedelta(hours=2))).timestamp() * 1000
    cases = [
        ("You've hit your session limit · resets 5:40pm (Europe/Berlin)", berlin_1700, 40),
        ("You've hit your session limit · resets 6pm (Europe/Berlin)", berlin_1700, 60),
        ("You've hit your session limit · resets 4pm (Europe/Berlin)", berlin_1700, 23 * 60),
        ("You've hit your session limit · resets 12:15am (Europe/Berlin)", berlin_1700, 7 * 60 + 15),
        ("You've hit your session limit · resets 12pm (Europe/Berlin)", berlin_1700, 19 * 60),
        ("You've hit your session limit · resets 4:58pm (Europe/Berlin)", berlin_1700, -2),  # rounded
        ("You've hit your session limit · resets 13pm (Europe/Berlin)", berlin_1700, None),
        # A dated reset (the weekly limit): the year that puts it after the notice.
        ("You've hit your weekly limit · resets Oct 20, 5pm (Europe/Berlin)", berlin_1700, 2 * 1440),
        ("You've hit your weekly limit · resets Oct 20, 5:30pm (Europe/Berlin)", berlin_1700, 2 * 1440 + 30),
        # Across the 2026-10-25 DST change: the offset at the reset, one hour more.
        ("You've hit your weekly limit · resets Oct 25, 5pm (Europe/Berlin)", berlin_1700, 7 * 1440 + 60),
        ("You've hit your weekly limit · resets Oct 18, 4:58pm (Europe/Berlin)", berlin_1700, -2),  # rounded
        ("You've hit your weekly limit · resets October 19, 9am (Europe/Berlin)", berlin_1700, 16 * 60),
        ("You've hit your weekly limit · resets Oct 19 at 9am (Europe/Berlin)", berlin_1700, 16 * 60),
        # Past the notice by more than the rounding: next year, too far out to be a limit.
        ("You've hit your weekly limit · resets Oct 17, 5pm (Europe/Berlin)", berlin_1700, None),
        ("You've hit your weekly limit · resets Feb 30, 5pm (Europe/Berlin)", berlin_1700, None),
        ("You've hit your weekly limit · resets Foo 20, 5pm (Europe/Berlin)", berlin_1700, None),
        ("You've hit your weekly limit · resets Ma 20, 5pm (Europe/Berlin)", berlin_1700, None),
        ("You've hit your weekly limit · resets Oct 20, 13pm (Europe/Berlin)", berlin_1700, None),
        ("You've hit your weekly limit · resets Oct 20, 5pm (Not/AZone)", berlin_1700, None),
        # Over a year boundary: a notice on Dec 30 resetting on Jan 2.
        ("You've hit your weekly limit · resets Jan 2, 9am (UTC)",
         dt.datetime(2026, 12, 30, 12, 0, tzinfo=dt.timezone.utc).timestamp() * 1000, 2 * 1440 + 21 * 60),
        # Two letters is no month: noticed in March, "Ma 20" read as March 20
        # would be two days out, so a minimum below three letters goes red here.
        ("You've hit your weekly limit · resets Ma 20, 5pm (Europe/Berlin)",
         dt.datetime(2026, 3, 18, 17, 0, tzinfo=dt.timezone(dt.timedelta(hours=1))).timestamp() * 1000, None),
        # The night the clocks go back: 2:55am happens twice (00:55Z, then
        # 01:55Z). Noticed at 01:58Z, the later instant is 3 minutes back.
        ("You've hit your weekly limit · resets Oct 25, 2:55am (Europe/Berlin)",
         dt.datetime(2026, 10, 25, 1, 58, tzinfo=dt.timezone.utc).timestamp() * 1000, -3),
        # Noticed at 02:30 on the FIRST pass (00:30Z), "2:20am" next comes on the
        # second pass (01:20Z), 50 minutes on. A wall-clock comparison reads
        # 02:20 < 02:30 and pushes it a year out, to UNKNOWN.
        ("You've hit your weekly limit · resets Oct 25, 2:20am (Europe/Berlin)",
         dt.datetime(2026, 10, 25, 0, 30, tzinfo=dt.timezone.utc).timestamp() * 1000, 50),
        # The same two DST rules hold for a time of day. Noticed at 22:00 CEST
        # the evening before, "2am" is the second pass (01:00Z), 5 hours on...
        ("You've hit your session limit · resets 2am (Europe/Berlin)",
         dt.datetime(2026, 10, 24, 20, 0, tzinfo=dt.timezone.utc).timestamp() * 1000, 5 * 60),
        # ...and noticed on the first pass at 02:30 CEST, "2:20am" is 50 minutes on, not a day.
        ("You've hit your session limit · resets 2:20am (Europe/Berlin)",
         dt.datetime(2026, 10, 25, 0, 30, tzinfo=dt.timezone.utc).timestamp() * 1000, 50),
        # Clocks forward, time of day: noticed 23:00 CET on 2026-03-28, "2:30am"
        # (a wall time Berlin skips) is the later reading, 01:30Z, 3.5 hours on.
        ("You've hit your session limit · resets 2:30am (Europe/Berlin)",
         dt.datetime(2026, 3, 28, 22, 0, tzinfo=dt.timezone.utc).timestamp() * 1000, 3 * 60 + 30),
        # A wall time the clocks skip (2026-03-29 02:00 -> 03:00 in Berlin) is
        # the later reading, 01:30Z: 9.5 hours after a 16:00Z notice.
        ("You've hit your weekly limit · resets Mar 29, 2:30am (Europe/Berlin)",
         dt.datetime(2026, 3, 28, 16, 0, tzinfo=dt.timezone.utc).timestamp() * 1000, 9 * 60 + 30),
        # A time printed rounded back across midnight / New Year is minutes ago, not a day / year out.
        ("You've hit your session limit · resets 11:59pm (UTC)",
         dt.datetime(2026, 11, 8, 0, 2, tzinfo=dt.timezone.utc).timestamp() * 1000, -3),
        ("You've hit your weekly limit · resets Dec 31, 11:59pm (UTC)",
         dt.datetime(2027, 1, 1, 0, 2, tzinfo=dt.timezone.utc).timestamp() * 1000, -3),
        # The first reset phrase in the tail decides, whichever form it takes.
        ("You've hit your session limit · resets 5:40pm (Europe/Berlin). Weekly: resets Nov 30, 5pm",
         berlin_1700, 40),
        ("You've hit your monthly spend limit · raise it at https://claude.ai/settings/usage"
         "?from=cc_cli_limit_message · your weekly limit resets Oct 20, 5pm (Europe/Berlin)", berlin_1700, 2 * 1440),
        ("You've hit your 5-hour limit · resets 6pm (Europe/Berlin)", berlin_1700, 60),
        ("You've hit your session limit · resets 5:40pm (Not/AZone)", berlin_1700, None),
        ("You've hit your session limit", berlin_1700, None),
    ]
    # A Python with zoneinfo but no zone data (Windows without tzdata) cannot
    # name the zone either, so the reset is UNKNOWN there, as with no zoneinfo.
    try:
        zones = ZoneInfo is not None and all(ZoneInfo(z) for z in ("Europe/Berlin", "UTC"))
    except ZoneInfoNotFoundError:
        zones = False
    for text, said, want_min in cases:
        got = limit_reset_ms(text, said)
        got_min = None if got is None else round((got - said) / 60000)
        if not zones and want_min is not None:
            want_min = None
        if got_min != want_min:
            bad.append(f"limit_reset_ms({text!r}) = {got_min}m after, want {want_min}")
    # A reset that names no zone is read in the local zone, with the offset AT
    # the reset: across the 2026-10-25 DST change that is an hour more. POSIX
    # only, because the local zone is switched with TZ + tzset, and only where
    # the C library has the zone (Python's zoneinfo may come from pip tzdata,
    # which libc does not read; without it TZ=Europe/Berlin silently means UTC).
    local_zone_cases = "local-zone cases SKIPPED (no time.tzset: Windows)"
    if hasattr(time, "tzset"):
        saved_tz = os.environ.get("TZ")
        os.environ["TZ"] = "Europe/Berlin"
        time.tzset()
        try:
            local_zone_cases = "local-zone cases SKIPPED (the C library has no Europe/Berlin)"
            if set(time.tzname) == {"CET", "CEST"}:
                local_zone_cases = "3 local-zone cases"
                for text, said, want_min in [
                        ("You've hit your weekly limit · resets Oct 25, 5pm", berlin_1700, 7 * 1440 + 60),
                        ("You've hit your weekly limit · resets Oct 20, 5pm", berlin_1700, 2 * 1440),
                        ("You've hit your session limit · resets 4pm",
                         dt.datetime(2026, 10, 24, 15, 0, tzinfo=dt.timezone.utc).timestamp() * 1000, 1440)]:
                    got = limit_reset_ms(text, said)
                    got_min = None if got is None else round((got - said) / 60000)
                    if got_min != want_min:
                        bad.append(f"limit_reset_ms({text!r}) under TZ=Europe/Berlin = {got_min}m after, "
                                   f"want {want_min}")
        finally:
            if saved_tz is None:
                os.environ.pop("TZ", None)
            else:
                os.environ["TZ"] = saved_tz
            time.tzset()
    ran = "<command-message>next-move</command-message>\n<command-name>/next-move</command-name>"
    for text, want_ran, want_any in [(ran, True, True), ("/next-move", False, True),
                                     ("/next-move 3a6ed95f --regrade wait-land-x", False, True),
                                     ("/next-move-foo", False, False),
                                     ("<command-name>/next-moves</command-name>", False, False),
                                     ("run /next-move later", False, False),
                                     ("<command-name>/close-finished-sessions</command-name>", False, False)]:
        if bool(NEXT_MOVE_RAN.search(text)) != want_ran or bool(NEXT_MOVE_ANY.search(text)) != want_any:
            bad.append(f"next-move match({text!r}) != ran {want_ran} / any {want_any}")
    now = 1_000_000_000_000
    tx = {"final_text": "done for now", "last_asst": now - 3600000, "last_prompt": now - 3600000,
          "last_prompt_text": ran, "task_prompts": 1, "final_text_at": now - 3600000}
    work = dict(tx, last_prompt_text="fix the bug")
    none = {}
    judge_cases = [
        ("ACTIVE", none, work, "STOPPED"),
        ("FOOTER-ONLY", none, work, "STOPPED"),
        ("ACTIVE", {"sessionStatus": "waiting_human"}, work, "HELD"),
        ("ACTIVE", none, tx, "HELD"),  # nudged 1h ago, no progress: the 4h hold
        ("ACTIVE", none, dict(tx, last_prompt=now - 25 * 3600000), "STOPPED"),  # past the 4h hold
        # Finished signals the close screen lets through as ACTIVE / FOOTER-ONLY / REVIVED:
        # a plain runner mark 30m after the last prompt and reply, nothing after it: finished, held
        ("ACTIVE", {"finished": True, "finishedAt": now - 1800000}, work, "HELD"),
        ("FOOTER-ONLY", {"sessionStatus": "finished"}, work, "HELD"),
        ("REVIVED", {"sessionStatus": "finished"}, work, "HELD"),
        # kept working 30m after its mark with no closeout: a turn after the finish reopened it (Phase 6)
        ("REVIVED", {"finished": True, "finishedAt": now - 1800000}, dict(work, last_asst=now), "STOPPED"),
        # ...and the one real revival: a prompt after the runner mark,
        ("REVIVED", {"finished": True, "finishedAt": now - 7200000}, work, "STOPPED"),
        # ...even beside coord's finished with no time: whether coord's finish came after that prompt is
        # UNKNOWN, so cfs.finish_state reads it revived (condition 4 cannot be ruled out) and both screens
        # follow it: close keeps it REVIVED, nudge sends /next-move, which records a re-finish if there was one.
        ("REVIVED", {"finished": True, "finishedAt": now - 7200000, "sessionStatus": "finished"}, work, "STOPPED"),
        # a /next-move the limit answered never ran: no hold once the limit resets
        # (with no zone data the reset is unreadable, so the row stays LIMITED)
        ("LIMITED", none, dict(tx, final_text="You've hit your session limit \u00b7 resets 1am (UTC)",
                                last_asst=now - 3600000), "STOPPED" if zones else "LIMITED"),
        # The reset is read against when the NOTICE was written. A tool-only
        # turn 30 minutes after a 00:44:40 notice moves last_asst past 1am,
        # which would push the reset to tomorrow's 1am and hold the row LIMITED.
        ("LIMITED", none, dict(tx, final_text="You've hit your session limit \u00b7 resets 1am (UTC)",
                                final_text_at=now - 3720000, last_asst=now - 1920000),
         "STOPPED" if zones else "LIMITED"),
        ("BUSY", none, tx, "BUSY"),
        ("FINISHED", none, tx, "FINISHED"),
        ("EXITED", none, None, "EXITED"),
        ("LIMITED", none, dict(tx, final_text="You've hit your session limit"), "LIMITED"),
    ]
    for verdict, facts, t, want in judge_cases:
        got = judge(verdict, [], facts, t, now, 24)[0]
        if got != want:
            bad.append(f"judge({verdict}, {facts}, prompt={t and t['last_prompt_text'][:20]!r}) = {got}, want {want}")
    # A held or finished row is never LIMITED, whatever its reset says: the
    # limit hand-off types /next-move into a LIMITED row, which reopens a
    # finished one. Only a prompt after every finish stamp revives it.
    # A zone-less reset is read in local time as the next such clock time, so
    # two hours after the notice is a reset still ahead with or without zone data.
    ahead = dt.datetime.fromtimestamp((now + 2 * 3600000) / 1000).astimezone()
    unreset = dict(work, final_text=f"You've hit your session limit · resets "
                   f"{ahead.hour % 12 or 12}:{ahead.minute:02d}{'pm' if ahead.hour >= 12 else 'am'}",
                   last_asst=now - 60000, final_text_at=now - 60000)
    unread = dict(work, final_text="You've hit your session limit")  # no reset phrase
    lim_h, lim_sn, lim_cf = 3600000, 1_790_000_000_000, {"sessionStatus": "finished"}  # a clock status_since accepts
    # a /next-move answered only by the limit notice never ran (cfs.last_ran_prompt
    # skips it), so the revival is weighed against the prompt before it
    unran = dict(unread, last_prompt_text=ran, nudge_replied=False, last_prompt=now - 3600000)
    limited_hold_cases = [  # (facts, tx, now, want)
        ({"finished": True, "finishedAt": now - 1800000}, dict(unreset, last_prompt=now - 3600000), now, "HELD"),
        ({"finished": True, "finishedAt": now - 1800000}, dict(unread, last_prompt=now - 3600000), now, "HELD"),
        ({"sessionStatus": "finished"}, unreset, now, "HELD"),  # coord finished, no finish time
        ({"sessionStatus": "waiting_human"}, unread, now, "HELD"),
        ({"finished": True, "finishedAt": now - 1800000}, None, now, "HELD"),  # transcript unreadable
        # revived: a real prompt after the mark, then the limit - still LIMITED
        ({"finished": True, "finishedAt": now - 7200000}, dict(unread, last_prompt=now - 3600000), now, "LIMITED"),
        ({"finished": True, "finishedAt": now - 7200000}, dict(unreset, last_prompt=now - 3600000), now, "LIMITED"),
        (none, unread, now, "LIMITED"),
        # ...but a /next-move that never ran is no revival: no prompt ran since the mark
        ({"finished": True, "finishedAt": now - 7200000}, dict(unran, last_ran_prompt=None), now, "HELD"),
        ({"finished": True, "finishedAt": now - 7200000}, dict(unran, last_ran_prompt=now - 5 * 3600000), now, "HELD"),
        # a real prompt after the mark, then a /next-move that never ran: still revived
        ({"finished": True, "finishedAt": now - 4 * 3600000}, dict(unran, last_ran_prompt=now - 3 * 3600000), now,
         "LIMITED"),
        # a /next-move that did run (a reply, or work) is a revival like any prompt
        ({"finished": True, "finishedAt": now - 7200000},
         dict(unran, nudge_replied=True, last_ran_prompt=now - 3600000), now, "LIMITED"),
        # coord's finish time on a plausible clock decides, as for any other verdict (cfs.finish_state, the
        # one finish rule): a runner mark newer than it does not, so a prompt after coord's stamp revives the row
        (dict(lim_cf, sessionStatusSince=lim_sn - lim_h * 2, finished=True, finishedAt=lim_sn - 1800000),
         dict(unread, last_prompt=lim_sn - lim_h), lim_sn, "LIMITED"),
        (dict(lim_cf, sessionStatusSince=lim_sn - lim_h * 2), dict(unread, last_prompt=lim_sn - lim_h), lim_sn, "LIMITED"),
        (dict(lim_cf, sessionStatusSince=lim_sn - 1800000), dict(unread, last_prompt=lim_sn - lim_h), lim_sn, "HELD"),
    ]
    for facts, t, at, want in limited_hold_cases:
        got = judge("LIMITED", [], facts, t, at, 24)[0]
        if got != want:
            bad.append(f"judge(LIMITED, {facts}, final={t and t['final_text'][:30]!r}) = {got}, want {want}")
    real = {"nudge": False, "work": 0, "final": "", "at": 1}
    nm = {"nudge": True, "work": 0, "final": "", "at": 2}  # a /next-move with no reply and no work
    for segs, want in [([], None), ([real], 1), ([real, nm], 1), ([real, nm, dict(nm, at=3)], 1), ([nm], None),
                       ([real, dict(nm, replied=True)], 2), ([real, dict(nm, work=3)], 2),
                       ([dict(nm, at=0), real, nm], 1)]:
        got = cfs.last_ran_prompt(segs)
        if got != want:
            bad.append(f"last_ran_prompt({segs}) = {got}, want {want}")
    # The /next-move holds: progress, futility, strike backoff, the backstop,
    # STUCK, and the coord / PR signals that hold or release them.
    h = 3600000
    fut = dict(tx, work_tools_since_nudge=0, nudge_streak=1)
    prog = dict(tx, work_tools_since_nudge=2, nudge_streak=0)
    hold_cases = [  # (tx, ext, cooldown, want, reason fragment)
        (prog, None, 48, "STOPPED", "made progress"),
        (fut, None, 48, "HELD", "no progress (strike 1"),
        (dict(fut, last_prompt=now - 5 * h), None, 48, "STOPPED", "hold expired (strike 1"),
        (dict(fut, nudge_streak=2, last_prompt=now - 5 * h), None, 48, "HELD", "strike 2"),
        (dict(fut, nudge_streak=2, last_prompt=now - 25 * h), None, 48, "STOPPED", "hold expired (strike 2"),
        (dict(fut, nudge_streak=2, last_prompt=now - 5 * h), None, 3, "STOPPED", "held 3h"),  # backstop caps it
        (dict(fut, last_prompt=now - 49 * h), None, 48, "STOPPED", "hold expired"),
        (dict(fut, nudge_streak=3), None, 48, "STUCK", "3 /next-move nudges"),
        (dict(fut, nudge_streak=3, last_prompt=now - 99 * h), None, 48, "STUCK", "not nudged again"),
        (prog, {"unknown": [], "open_gate": ("1e08a531", "pr_merged")}, 48, "HELD", "awaiting gate 1e08a531"),
        (fut, {"unknown": [], "stop_class": "B", "intervention_id": "abcdef12-x"}, 48, "HELD", "class B"),
        (dict(fut, last_prompt=now - 49 * h), {"unknown": [], "stop_class": "B", "intervention_id": "a"}, 48,
         "STOPPED", "hold expired"),
        (prog, {"unknown": [], "stop_class": "E", "intervention_id": "abcdef12"}, 48, "HELD", "close candidate"),
        (fut, {"unknown": [], "stop_class": "A"}, 48, "HELD", "no progress"),
        (fut, {"unknown": ["gates UNKNOWN (door exit 3)"]}, 48, "HELD", "gates UNKNOWN (door exit 3)"),
        (prog, {"unknown": ["gates UNKNOWN (x)"]}, 48, "STOPPED", "gates UNKNOWN (x)"),
        (fut, {"unknown": [], "gate_closed": ("1e08a531", "pr_merged", "cleared")}, 48, "STOPPED",
         "gate 1e08a531 (pr_merged) recorded by the last /next-move went cleared"),
        (dict(fut, nudge_streak=3), {"unknown": [], "gate_closed": ("a", "b", "cleared")}, 48, "STUCK", "3 /next"),
        (fut, {"unknown": [], "pr_changed": "o/r#7"}, 48, "STOPPED", "PR o/r#7 changed"),
        (fut, {"unknown": ["PR state UNKNOWN (o/r#7)"]}, 48, "HELD", "PR state UNKNOWN"),
        (dict(fut, nudge_streak=3), {"unknown": [], "pr_changed": "o/r#7"}, 48, "STUCK", "made no progress"),
    ]
    for t, ext, cool, want, frag in hold_cases:
        got, why = judge("ACTIVE", [], none, t, now, cool, False, ext)
        if got != want or frag not in "; ".join(why):
            bad.append(f"hold(streak={t.get('nudge_streak')}, work={t.get('work_tools_since_nudge')}, "
                       f"ext={ext}) = {got} {why}, want {want} with {frag!r}")
        code = next(c for f, c in HOLD_CODES if f in "; ".join(why))
        if cfs.codes_of(why) != [code]:
            bad.append(f"hold(ext={ext}) = {got} codes {cfs.codes_of(why)}, want [{code!r}]: {why}")
    # Every literal verdict site names a literal code; STOPPED alone hands on the
    # screen's. The roster is pinned for the reason cfs.CLOSE_REASON_CODES is.
    with open(__file__, encoding="utf-8") as f:
        own_source = f.read()
    missing, codes, loose = cfs.verdict_site_audit(own_source, {"judge", "nudge_hold", "finished_hold", "status_hold",
                                                                "runner_hold"},
                                                   carried=("STOPPED",))
    if missing or loose:
        bad.append(f"verdict site(s) with no reason code: {missing}; code(s) that are not literals: {loose}")
    if codes != NUDGE_REASON_CODES:
        bad.append(f"nudge judge's codes moved: added {sorted(codes - NUDGE_REASON_CODES)}, "
                   f"removed {sorted(NUDGE_REASON_CODES - codes)}")
    for code in codes:
        if not re.fullmatch(r"[a-z][a-z0-9_.]*", code):
            bad.append(f"reason code {code!r} is outside coord's grammar")
    code_cases = [  # (verdict in, reasons in, facts, tx, ext, want verdict, want codes)
        ("ACTIVE", [], none, fut, None, "HELD", ["held.no_progress"]),
        ("ACTIVE", [cfs.coded("active.no_marker", "m")], none, fut, None, "HELD", ["held.no_progress", "active.no_marker"]),
        ("ACTIVE", [cfs.coded("active.no_marker", "m")], none, prog, None, "STOPPED",
         ["stopped.progress_since_nudge", "active.no_marker"]),
        ("ACTIVE", [], none, fut, {"unknown": [], "open_gate": ("g", "k")}, "HELD", ["held.awaiting_gate"]),
        ("ACTIVE", [], none, dict(fut, nudge_streak=3), None, "STUCK", ["stuck.no_progress_strikes"]),
        ("ACTIVE", [], dict(none, sessionStatus="waiting_human"), tx, None, "HELD", ["held.waiting_human"]),
        ("ACTIVE", [], dict(none, sessionStatus="finished"), dict(tx, final_text="done"), None, "HELD",
         ["held.coord_finished"]),
        ("ACTIVE", [], dict(none, finished=True, finishedAt=now), dict(tx, last_prompt=now - h), None, "HELD",
         ["held.runner_finished"]),
        ("LIMITED", [], none, None, None, "LIMITED", ["limited.transcript_unreadable"]),
        ("LIMITED", [], none, dict(tx, final_text="You've hit your session limit"), None, "LIMITED",
         ["limited.reset_unreadable"]),
        ("BUSY", [cfs.coded("busy.idle_floor", "i")], none, tx, None, "BUSY", ["busy.idle_floor"]),
    ]
    for verdict, why_in, facts, t, ext, want, codes in code_cases:
        got, why = judge(verdict, why_in, facts, t, now, 48, False, ext)
        if got != want or cfs.codes_of(why) != codes:
            bad.append(f"judge({verdict}, ext={ext}) = {got} codes {cfs.codes_of(why)}, want {want} {codes}")
    # The limit's reset, either side of it: only the time decides which code.
    # The notice was written at 17:00: judge reads final_text_at, falling back to last_asst.
    limit = dict(tx, final_text="You've hit your session limit · resets 5:40pm (Europe/Berlin)", last_asst=berlin_1700,
                 final_text_at=berlin_1700)
    for at, want, codes in [(berlin_1700, "LIMITED", ["limited.not_reset"]),
                            (berlin_1700 + 3 * h, "STOPPED", ["limited.reset_passed"])]:
        got, why = judge("LIMITED", [], none, dict(limit, last_prompt=at - 2 * h, last_prompt_text="fix it"), at, 48)
        if got != want or cfs.codes_of(why)[:1] != codes:
            bad.append(f"judge(LIMITED at {at}) = {got} {cfs.codes_of(why)}, want {want} {codes}")
    # Both finish stamps: the row is named for coord's, which cfs.finish_state prefers. The
    # clock is real because status_since refuses a stamp before its floor.
    wall = int(time.time() * 1000)
    for coord_at, marker_at, want_code in [(wall - 2 * h, wall - h, "held.coord_finished"),
                                           (wall - h, wall - 2 * h, "held.coord_finished")]:
        got, why = judge("ACTIVE", [], {"sessionStatus": "finished", "sessionStatusSince": coord_at, "finished": True,
                                        "finishedAt": marker_at}, dict(tx, last_prompt=wall - 3 * h), wall, 48)
        if got != "HELD" or cfs.codes_of(why) != [want_code]:
            bad.append(f"judge(coord at {coord_at}, marker at {marker_at}) = {got} {cfs.codes_of(why)}, want {want_code}")
    # The segment counts behind them (close-finished-sessions.nudge_facts).
    def seg(nudge, work=0, final="ok"):
        return {"nudge": nudge, "work": work, "final": final}
    limit_msg = "You've hit your session limit \u00b7 resets 5pm"
    for segs, want in [
        ([seg(False, 3), seg(True, 1)], (1, 0)),                              # progress
        ([seg(False, 3), seg(True)], (0, 1)),                                 # futile, strike 1
        ([seg(True), seg(True), seg(True)], (0, 3)),                          # three in a row -> STUCK
        ([seg(True), seg(True), seg(True, 2)], (2, 0)),                       # progress after two: reset
        ([seg(True), seg(False), seg(True)], (0, 1)),                         # a real prompt ends the streak
        ([seg(True, 1), seg(True), seg(True)], (0, 2)),                       # progress before ends it too
        ([seg(True), seg(True, 0, limit_msg)], (0, 1)),                       # a limited nudge is skipped
        ([seg(False)], (0, 0)),
        ([], (0, 0)),
    ]:
        if cfs.nudge_facts(segs) != want:
            bad.append(f"nudge_facts({segs}) = {cfs.nudge_facts(segs)}, want {want}")
    # What the pass ledger records from those counts: unmeasured is None, never False.
    nudge_tx = {"last_prompt_text": "/next-move"}
    for t, want in [
        (dict(nudge_tx, work_tools_since_nudge=2, nudge_replied=False), True),
        (dict(nudge_tx, work_tools_since_nudge=0, nudge_replied=True), False),
        (dict(nudge_tx, work_tools_since_nudge=0, nudge_replied=False, nudge_streak=1), None),
        ({"last_prompt_text": "fix the bug", "work_tools_since_nudge": 3, "nudge_replied": False}, None),
        ({"last_prompt_text": None}, None),
        (None, None),
    ]:
        if progress_since_nudge(t) is not want:
            bad.append(f"progress_since_nudge({t}) = {progress_since_nudge(t)}, want {want}")
    # A limit-answered /next-move never ran: the screen reads it LIMITED and it holds nothing.
    if judge("LIMITED", [], none, dict(fut, final_text="You've hit your session limit"), now, 48)[0] != "LIMITED":
        bad.append("a limit-answered /next-move was held instead of staying LIMITED")
    for block, want in [({"type": "tool_use", "name": "Edit", "input": {}}, True),
                        ({"type": "tool_use", "name": "Bash", "input": {"command": "git -C x commit -m y"}}, True),
                        ({"type": "tool_use", "name": "Bash", "input": {"command": "gh pr create --title t"}}, True),
                        ({"type": "tool_use", "name": "Bash", "input": {"command": "git log --oneline"}}, False),
                        ({"type": "tool_use", "name": "Bash", "input": {"command": "git -C d push origin x"}}, True),
                        ({"type": "tool_use", "name": "Bash", "input": {"command": "git status; echo commit"}}, False),
                        ({"type": "tool_use", "name": "Bash", "input": {"command": "gh pr view 3"}}, False),
                        ({"type": "tool_use", "name": "Bash", "input": {"command": "qontinui-pr create --title t"}}, True),
                        ({"type": "tool_use", "name": "Bash", "input": {"command": "qontinui-pr.exe create --title t"}},
                         True),
                        ({"type": "tool_use", "name": "Bash", "input": {"command": "qontinui-pr --help"}}, False),
                        ({"type": "tool_use", "name": "Read", "input": {}}, False),
                        ({"type": "tool_use", "name": "Write", "input": {"file_path": "/x/.qontinui/scratch/row.json"}},
                         False),
                        ({"type": "tool_use", "name": "Write", "input": {"file_path": "/tmp/e1.json"}}, False),
                        ({"type": "tool_use", "name": "Edit", "input": {"file_path": "/w/repo/scripts/x.py"}}, True),
                        ({"type": "tool_use", "name": "Edit", "input": {"file_path": "/w/repo/src/temp/x.py"}}, True),
                        ({"type": "tool_use", "name": "Write", "input": {"file_path": "/w/.agent-scratch/n.md"}}, False),
                        ({"type": "tool_use", "name": "mcp__coord-mcp__coord_overlord_record", "input": {}}, False),
                        ({"type": "tool_use", "name": "mcp__coord-mcp__coord_register_gate", "input": {}}, False)]:
        if cfs.is_work_tool(block) != want:
            bad.append(f"is_work_tool({block['name']} {block['input']}) != {want}")
    # A finished signal with a finish time beside a "work remains" message is
    # contradicted, and nudged so /next-move reconciles it (Phase 6; it was
    # CONTRADICTED, for the operator); so is a coord finish with no time to weigh it against, because a reply
    # that says work remains needs no finish time to contradict the finish (the time only dates a revival).
    still = dict(work, final_text="The deploy is still running; I'll check it in an hour.")
    for facts, t, want, frag in [
        ({"finished": True, "finishedAt": now - 42 * h}, dict(still, last_prompt=now - 43 * h, last_asst=now - 43 * h),
         "STOPPED", ("contradicts", "runner finished marker (", "the final message says work remains")),
        ({"sessionStatus": "finished"}, still, "STOPPED",
         ("contradicts", "no finish time", "the final message says work remains")),
        # ...while a coord finish with no time beside a plain landed message stays a hold: nothing contradicts it
        ({"sessionStatus": "finished"}, dict(work, final_text="PR #3 landed. SAFE TO CLOSE."), "HELD", "no finish time"),
        ({"finished": True, "finishedAt": now - 1800000}, work, "HELD", "runner finished marker ("),
    ]:
        got, why = judge("ACTIVE", [], facts, t, now, 48)
        if got != want or not all(f in "; ".join(why) for f in ((frag,) if isinstance(frag, str) else frag)):
            bad.append(f"finished hold({facts}, {t['final_text'][:30]!r}) = {got} {why}, want {want} with {frag!r}")
    # Coord's finish time (sessionStatusSince) against the last prompt (`sw` was
    # prompted 1h before `sn`, a plausible clock): after it is a revival, none
    # after it a finish. Both screens read ONE finish time, coord's where usable,
    # else the runner mark's (cfs.finish_state, plan Phase 6; nudge used to hold on
    # the newer of the two, D5); anything status_since reads as UNKNOWN, or a stamp
    # ahead of this clock, holds on the no-time reason. A fragment tuple must all
    # appear in the reasons.
    sn = 1_790_000_000_000
    sw = dict(work, last_prompt=sn - h, last_asst=sn - h, final_text_at=sn - h)
    ss = dict(sw, final_text=still["final_text"])
    lp = sw["last_prompt"]
    no_time = "coord session_status=finished (no finish time to compare a revival against)"
    by_time = ("coord session_status=finished (", "ago), no prompt since")
    reopened = ("coord finished", "then prompted")
    cf = {"sessionStatus": "finished"}
    since_cases = [  # (screen verdict, facts, tx, want, reason fragment(s))
        ("REVIVED", dict(cf, sessionStatusSince=sn - 2 * h), sw, "STOPPED", ""),
        ("REVIVED", dict(cf, sessionStatusSince=sn - 2 * h), ss, "STOPPED", ""),  # whatever the message says
        ("ACTIVE", dict(cf, sessionStatusSince=sn - 1800000), sw, "HELD", by_time),
        ("REVIVED", dict(cf, sessionStatusSince=lp - 500), sw, "HELD", by_time),  # within the 1 s tolerance
        ("REVIVED", dict(cf, sessionStatusSince=lp - 1000), sw, "HELD", by_time),  # exact edge: prompt == since + 1 s
        ("REVIVED", dict(cf, sessionStatusSince=lp - 1001), sw, "STOPPED", ""),  # just past it
        ("ACTIVE", dict(cf, sessionStatusSince=sn - 1800000), dict(sw, last_prompt=None), "HELD", by_time),
        # coord's finish beside a "work remains" message is contradicted: nudged, both signals named
        ("ACTIVE", dict(cf, sessionStatusSince=sn - 1800000), ss, "STOPPED",
         ("contradicts", "coord session_status=finished (", "work remains")),
        ("ACTIVE", cf, ss, "STOPPED", ("contradicts", no_time, "work remains")),  # no time to date it: still contradicted
        ("REVIVED", cf, sw, "HELD", no_time),
        ("REVIVED", dict(cf, sessionStatusSince=None), sw, "HELD", no_time),
        ("REVIVED", dict(cf, sessionStatusSince=str(sn - 2 * h)), sw, "HELD", no_time),
        ("REVIVED", dict(cf, sessionStatusSince=float(sn - 2 * h)), ss, "STOPPED", ("contradicts", no_time, "work remains")),
        ("REVIVED", dict(cf, sessionStatusSince=True), sw, "HELD", no_time),
        ("REVIVED", dict(cf, sessionStatusSince=0), sw, "HELD", no_time),
        ("REVIVED", dict(cf, sessionStatusSince=-1), sw, "HELD", no_time),
        ("REVIVED", dict(cf, sessionStatusSince=1_000_000_000), sw, "HELD", no_time),  # seconds, not ms
        ("REVIVED", dict(cf, sessionStatusSince=sn + 10 * 60000), sw, "HELD", no_time),  # in the future
        # a stamp ahead of this clock is no usable time for either screen (the close screen's guard)
        ("REVIVED", dict(cf, sessionStatusSince=sn + 2 * 60000), sw, "HELD", no_time),
        # ...and beside a message that says work remains each of those unusable stamps is contradicted, not held
    ] + [("REVIVED", dict(cf, sessionStatusSince=stamp), ss, "STOPPED", ("contradicts", no_time, "work remains"))
         for stamp in (None, str(sn - 2 * h), True, 0, -1, 1_000_000_000, sn + 10 * 60000, sn + 2 * 60000)] + [
        # ...but a TIMED runner mark that nothing reopened keeps its marker-dated contradiction, not the no-time one:
        # the undated arm falls through to the dated test, so the reason names the mark and never a missing finish
        # time. This pin fails if the undated verdict is returned ahead of that test.
        ("ACTIVE", dict(cf, finished=True, finishedAt=sn - 1800000), ss, "STOPPED",
         ("contradicts", "runner finished marker (", "the final message says work remains", "!no finish time")),
        # the runner marker and coord's time disagree: coord's usable stamp decides, either way round
        ("REVIVED", dict(cf, finished=True, finishedAt=sn - 2 * h, sessionStatusSince=sn - 1800000), sw,
         "HELD", by_time),  # a re-finish after the revival
        ("ACTIVE", dict(cf, finished=True, finishedAt=sn - 1800000, sessionStatusSince=sn - 2 * h), sw,
         "STOPPED", reopened),  # coord's stamp predates the prompt: revived, as the close screen reads it (D5)
        ("ACTIVE", dict(cf, finished=True, finishedAt=sn - 1800000, sessionStatusSince=sn - 2 * h), ss,
         "STOPPED", reopened),
        ("REVIVED", dict(cf, finished=True, finishedAt=lp - 500, sessionStatusSince=sn - 2 * h), sw,
         "STOPPED", reopened),  # the marker inside the 1 s tolerance does not matter beside coord's stamp
        ("ACTIVE", dict(cf, finished=True, finishedAt=sn - 1200000, sessionStatusSince=sn - 1800000), sw,
         "HELD", by_time + ("!runner finished marker",)),  # both after the prompt: coord's time is named
        # every stamp older than the prompt is a revival
        ("REVIVED", dict(cf, finished=True, finishedAt=sn - 2 * h, sessionStatusSince=sn - 90 * 60000), sw,
         "STOPPED", ""),
        ("REVIVED", dict(cf, finished=True, finishedAt=None, sessionStatusSince=sn - 2 * h), sw, "STOPPED", ""),
        # the runner marker alone keeps its 1 s band
        ("REVIVED", {"finished": True, "finishedAt": lp - 1000}, sw, "HELD", "runner finished marker ("),
        ("REVIVED", {"finished": True, "finishedAt": lp - 1001}, sw, "STOPPED", ""),
        # a time on a status that is not finished is no finish time: the marker decides
        ("ACTIVE", {"finished": True, "finishedAt": sn - 2 * h, "sessionStatus": "working",
                    "sessionStatusSince": sn - 1800000}, sw, "STOPPED", ""),
    ]
    for verdict, facts, t, want, frag in since_cases:
        got, why = judge(verdict, [], facts, t, sn, 48)
        said = "; ".join(why)
        if got != want or not all((f[1:] not in said) if f.startswith("!") else (f in said)
                                  for f in ((frag,) if isinstance(frag, str) else frag)):
            bad.append(f"finish time judge({verdict}, {facts}, prompt={t.get('last_prompt')}) = {got} {why}, "
                       f"want {want} with {frag!r}")
    # Plan Phase 6: a later turn, or the session's own record, reopens a finish, and the reopened row goes
    # to /next-move instead of sitting held while the close screen keeps it open. `fm` is the runner mark,
    # 30 minutes after `sw`'s last prompt. (screen verdict, facts, tx, want, reason fragment(s))
    fm = sn - 1800000
    mark = {"finished": True, "finishedAt": fm}
    woke = "Woke on schedule; the check it was set for already ran, so there is nothing to do here."
    bus = ("<system-reminder>Session Bus stuck_pr_nudge message. Message: PR #7 has had no review for three "
           "days</system-reminder>")
    shut = dict(sw, final_text="PR #3 landed.\n\nSAFE TO CLOSE")
    phase6_cases = [
        # N5: its own scheduled wake opened a turn 5 or 40 minutes after the mark (it was HELD)
        ("REVIVED", mark, dict(sw, last_turn_open=fm + 5 * 60000, last_turn_open_text=cfs.SCHEDULED_WAKE,
                               last_asst=fm + 5 * 60000 + 30000, final_text=woke), "STOPPED",
         ("marked finished", "a turn opened")),
        ("REVIVED", mark, dict(sw, last_turn_open=fm + 40 * 60000, last_turn_open_text=cfs.SCHEDULED_WAKE,
                               last_asst=fm + 40 * 60000 + 30000, final_text=woke), "STOPPED", "a turn opened"),
        # N8: a Session Bus delivery after the mark opened a turn, and the session worked on it (it was HELD)
        ("REVIVED", mark, dict(sw, last_turn_open=fm + 3 * 60000, last_turn_open_text=bus, last_asst=fm + 8 * 60000),
         "STOPPED", ("a turn opened", "Session Bus")),
        # ...and the same delivery pasted as a prompt reads the same (retention)
        ("REVIVED", mark, dict(sw, last_prompt=fm + 3 * 60000, last_prompt_text="pasted: " + bus,
                               last_turn_open=fm + 3 * 60000, last_turn_open_text="pasted: " + bus,
                               last_asst=fm + 8 * 60000), "STOPPED", "then prompted"),
        # the dead zone: a runner mark beside a well-formed No is nudged, both signals named (it was CONTRADICTED)
        ("CONTRADICTED", mark, dict(sw, final_text="Pushed the fix to #12.\n\n**Safe to close:** no - PR #12 is still open."),
         "STOPPED", ("contradicts", "runner finished marker (", "says work remains (not safe to close)")),
        # ...and a runner mark beside coord's working (the close screen's CONTRADICTED since Phase 2)
        ("CONTRADICTED", dict(mark, sessionStatus="working"), sw, "STOPPED",
         ("contradicts", "coord session_status reads working, not finished")),
        # ...while beside coord's waiting_human it waits for the operator's answer
        ("CONTRADICTED", dict(mark, sessionStatus="waiting_human"), sw, "HELD", "waiting_human"),
        # D5: coord's stamp before the last prompt and the runner mark after it: revived, as close reads it
        ("REVIVED", dict(cf, sessionStatusSince=sn - 2 * h, finished=True, finishedAt=fm), sw, "STOPPED", reopened),
        # retention: coord finished with no usable time stays held (unconfirmed)
        ("REVIVED", dict(cf, sessionStatusSince=None), sw, "HELD", no_time),
        # a finish only the final reply states is nudged so /next-move records it (the close screen withholds it)
        ("CLOSEOUT", {"sessionStatus": "working"}, shut, "STOPPED", "records the finish"),
        ("FOOTER-FINISHED", {}, shut, "STOPPED", "records the finish"),
        ("CLOSEOUT", dict(mark, sessionStatus="working", finishedAt=sn - 2 * h), shut, "STOPPED",
         ("records the finish", "marked finished")),  # revived after its mark, then closed out again
        ("CLOSEOUT", {"sessionStatus": "waiting_human"}, shut, "HELD", "waiting_human"),
        # ...unless its last /next-move changed nothing: the futile-nudge hold still applies
        ("CLOSEOUT", {"sessionStatus": "working"}, dict(shut, last_prompt_text=ran, work_tools_since_nudge=0,
                                                         nudge_streak=1), "HELD", "no progress (strike 1"),
    ]
    for verdict, facts, t, want, frag in phase6_cases:
        got, why = judge(verdict, [], facts, t, sn, 48)
        if got != want or not all(f in "; ".join(why) for f in ((frag,) if isinstance(frag, str) else frag)):
            bad.append(f"finish rule judge({verdict}, {facts}, turn opened {t.get('last_turn_open')}) = {got} {why}, "
                       f"want {want} with {frag!r}")
    # (its last reply predates the mark too: work long after a mark is a revival under the shared rule)
    stale = judge("ACTIVE", [], {"finished": True, "finishedAt": now - 50 * h},
                  dict(work, last_prompt=now - 51 * h, last_asst=now - 51 * h + 60000), now, 48)
    if stale[0] != "HELD" or "finished marker stale" not in stale[1][0]:
        bad.append(f"a 50h-old finished marker = {stale}, want HELD with 'finished marker stale'")
    # The gate ids an intervention row records, and the PR references a message names.
    full = "9ac4eb79-1751-4498-97c6-e94c8eae92f8"
    ev = {"regrade": {"gate_id": full}, "wait_gates": [{"gate_id": "1e08a531,418aa291"}, {"gate_id": None}]}
    if recorded_gate_ids(ev) != [full, "1e08a531", "418aa291"] or recorded_gate_ids({"regrade": None}) != []:
        bad.append(f"recorded_gate_ids = {recorded_gate_ids(ev)}")
    refs = pr_refs("Waiting on acme/api#3213 and #2051; gadgets#9 and x#y. #2051 again; check #64 passed, "
                   "step #3 too, Phase 2 #3, issue #44, see README.md#3.", "acme/widgets")
    if refs != ["acme/api#3213", "acme/widgets#2051", "acme/gadgets#9"]:
        bad.append(f"pr_refs = {refs}")
    asked = []
    if pr_refs("only acme/api#1 here", lambda: asked.append(1) or "acme/widgets") != ["acme/api#1"] or asked:
        bad.append("pr_refs resolved the session repo for a message with no bare reference")
    for pr, want in [({"mergedAt": "2026-10-18T10:00:00Z"}, cfs.ms("2026-10-18T10:00:00Z")),
                     ({"commits": [{"committedDate": "2026-10-18T09:00:00Z"}, {"committedDate": "2026-10-18T11:00:00Z"}],
                       "closedAt": None}, cfs.ms("2026-10-18T11:00:00Z")),
                     ({"state": "OPEN", "commits": []}, None)]:
        if pr_moved_at(pr) != want:
            bad.append(f"pr_moved_at({pr}) = {pr_moved_at(pr)}, want {want}")
    if pr_refs("see #12", None) != [] or len(pr_refs(" ".join(f"#{i}" for i in range(9)), "o/r")) != MAX_PRS:
        bad.append("pr_refs: a bare ref with no repo, or the cap")
    # external_signals over a fake coord door: an open gate holds; a failing door is UNKNOWN, never "no gate".
    # The fake door is a /bin/sh script, so this block needs a POSIX shell.
    if sys.platform != "win32":
        with tempfile.TemporaryDirectory() as d:
            door = os.path.join(d, "door")
            nudged = now - h
            row_at = dt.datetime.fromtimestamp((nudged + 60000) / 1000, dt.timezone.utc).isoformat()
            reply = {"interventions": [{"observed_at": row_at, "stop_class": "A", "intervention_id": "i1",
                                        "evidence": {"regrade": {"gate_id": full}}}]}
            gate = {"gates": [{"verdict": "open", "muted": False, "predicate_kind": "time_elapsed"}]}
            with open(door, "w") as f:
                f.write("#!/bin/sh\ncase \"$2\" in\n"
                        f"coord_overlord_interventions) echo '{json.dumps({'content': [{'type': 'text', 'text': json.dumps(reply)}]})}';;\n"
                        f"coord_gate_list) echo '{json.dumps({'content': [{'type': 'text', 'text': json.dumps(gate)}]})}';;\n"
                        "*) exit 3;;\nesac\n")
            os.chmod(door, 0o755)
            ntx = dict(fut, last_prompt=nudged, cwd=None)
            saved_env = os.environ.get("NSS_COORD_DOOR")
            try:
                os.environ["NSS_COORD_DOOR"] = door
                got = external_signals(ntx, {"claudeSessionId": "s"}, use_gh=False)
                if (got or {}).get("open_gate") != (full[:8], "time_elapsed"):
                    bad.append(f"external_signals(open gate) = {got}")
                with open(door, "w") as f:
                    f.write("#!/bin/sh\necho 'refused' >&2; exit 3\n")
                got = external_signals(ntx, {"claudeSessionId": "s"}, use_gh=False)
                if not got or got.get("open_gate") or not any("gates UNKNOWN" in u for u in got["unknown"]):
                    bad.append(f"external_signals(failing door) = {got}")
                if external_signals(work, {"claudeSessionId": "s"}) is not None:
                    bad.append("external_signals read coord for a row whose last prompt is not /next-move")
                got = external_signals(ntx, {"claudeSessionId": "s"}, use_coord=False, use_gh=False)
                if got != {"unknown": ["gates UNKNOWN (--no-coord)"]}:
                    bad.append(f"external_signals(--no-coord) = {got}")
                # An empty interventions list says so; a closed gate after the nudge releases.
                closed_gate = {"gates": [{"verdict": "cleared", "muted": False, "predicate_kind": "pr_merged",
                                          "cleared_at": row_at}]}
                for interventions, gates, check in [
                        ([], gate, lambda g: "no intervention row for this session in this tenant" in g["unknown"]),
                        ([dict(reply["interventions"][0], evidence={"wait_gates": [{"gate_id": full}]})], closed_gate,
                         lambda g: g.get("gate_closed") == (full[:8], "pr_merged", "cleared")),
                        # the re-grade gate clearing on its timer is not a change
                        (reply["interventions"],
                         {"gates": [dict(closed_gate["gates"][0], predicate_kind="time_elapsed")]},
                         lambda g: not g.get("gate_closed")),
                        # a WAIT gate on a time predicate clearing is one
                        ([dict(reply["interventions"][0], evidence={"wait_gates": [{"gate_id": full}]})],
                         {"gates": [dict(closed_gate["gates"][0], predicate_kind="time_elapsed")]},
                         lambda g: g.get("gate_closed") == (full[:8], "time_elapsed", "cleared"))]:
                    with open(door, "w") as f:
                        f.write("#!/bin/sh\ncase \"$2\" in\n"
                                f"coord_overlord_interventions) echo '{json.dumps({'content': [{'type': 'text', 'text': json.dumps({'interventions': interventions})}]})}';;\n"
                                f"coord_gate_list) echo '{json.dumps({'content': [{'type': 'text', 'text': json.dumps(gates)}]})}';;\n"
                                "*) exit 3;;\nesac\n")
                    got = external_signals(ntx, {"claudeSessionId": "s"}, use_gh=False)
                    if not got or not check(got):
                        bad.append(f"external_signals(interventions={len(interventions)}, gates={gates}) = {got}")
                # A PR that got a commit after the /next-move turn releases a futile hold; a gh failure is UNKNOWN.
                gh = os.path.join(d, "gh")
                for body, rc, want in [({"state": "OPEN", "commits": [{"committedDate": "2030-01-01T00:00:00Z"}]}, 0,
                                        "pr_changed"),
                                       ({"state": "OPEN", "commits": [{"committedDate": "2001-01-01T00:00:00Z"}]}, 0,
                                        None),
                                       ({}, 1, "PR state UNKNOWN (acme/api#5)")]:
                    with open(gh, "w") as f:
                        f.write(f"#!/bin/sh\necho '{json.dumps(body)}'\nexit {rc}\n")
                    os.chmod(gh, 0o755)
                    os.environ["NSS_GH"] = gh
                    ext = {"unknown": []}
                    pr_signals(dict(ntx, final_text="waiting on acme/api#5"), now - h, ext)
                    ok = (ext.get("pr_changed") == "acme/api#5" if want == "pr_changed" else
                          want in ext["unknown"] if want else not ext.get("pr_changed") and not ext["unknown"])
                    if not ok:
                        bad.append(f"pr_signals(gh rc {rc}, {body}) = {ext}, want {want}")
            finally:
                os.environ.pop("NSS_GH", None)
                if saved_env is None:
                    os.environ.pop("NSS_COORD_DOOR", None)
                else:
                    os.environ["NSS_COORD_DOOR"] = saved_env
    # Completion reports. True rows are the headlines of real sessions on
    # 2026-10-18; False rows are reports that still owe work (review round 1).
    complete_cases = [
        ("No follow-up PR is needed for #1550, so I opened none and changed nothing.\n\n- **Wiring:** ok", True),
        ("PR #251 left nothing that needs a follow-up PR, so I opened none and made no changes.", True),
        ("I found nothing to follow up on from #3112, so I opened no PR and changed nothing.", True),
        ("The feature from #1898 is fully wired, so I made no follow-up changes and opened no PR.", True),
        ("I made no follow-up changes and opened no pull request. The follow-up for #8 isn't needed.", True),
        ("I found no follow-up work for PR #4, so I made no changes and opened no pull request.", True),
        ("I reviewed the merged change and found nothing to add, so I opened no code follow-up PR.", True),
        ("No follow-up PR is needed for #1815, so I made no changes.\n\n- **Gaps:** none.", True),
        # still owing work
        ("I made no changes: allocate-worktree.sh refused with exit 10, so I stopped here.", False),
        ("Made no changes; I can't push from this box (credential missing).", False),
        ("I made no changes yet. The plan needs vetting before Phase 2 can start.", False),
        ("Nothing to do until CI on #2535 goes green; then it can be merged.", False),
        ("Nothing to fix in the parser. The bug is in the runner; it remains open.", False),
        ("No follow-up PR is needed for #1550, but #1551 still needs one for the schema bump.", False),
        ("The UI is fully wired, but the backend route is missing, so the button 404s.", False),
        ("Nothing is owed by this session; the operator must run the migration before Phase 3.", False),
        ("No follow-up PR was needed. Pre-existing CI failure on main blocks the merge train.", False),
        ("PR #12 needs one more change. No follow-up PR is needed for #11.", False),
        ("I found nothing to follow up on in qontinui-web.\n- **Needs a decision:** #1922 is still open.", False),
        ("Nothing needs a follow-up PR from me.\n- **Open item for the operator:** run Phase 3a soon.", False),
        ("No follow-up PR is needed.\n\nTell me if you want me to dig into the shim.", False),
        ("No follow-up PR is needed for #1550. I'll check the deploy once the train lands #1551.\n"
         + "- evidence line.\n" * 120, False),  # the veto sits early in a long message
        ("#2781 has landed, and the closing step on #2535 is done.", False),  # no recognised phrase: nudged
        # unfinished work named after the headline (review round 2)
        ("No follow-up PR is needed for #1550. Phase 3 of the plan is next and has not started.", False),
        ("No follow-up PR is needed for #1550; the remaining work is Phase 3, which I have not started.", False),
        ("Nothing is owed on #12. #13 is open and unstarted.", False),
        ("No follow-up PR is needed for the docs. The runner change is unimplemented; I ran out of context.", False),
        ("No follow-up PR is needed for #1550. CI on #1551 is red.", False),
        ("No follow-up PR is needed for #1550. Phase 2 is deferred to a later session.", False),
        # plan 2026-11-21-triage-sessions-watch-misses-a-spinner-drawn-without-esc-to-interrupt-and-closeout-
        # grammar-admits-unfinished-work, review round 2: a watched open PR is not owed work, as phrase_hits reads it
        ("No follow-up is needed. PR #3 is not merged yet; a gate watches the merge.", True),
        ("No follow-up is needed. PR #3 is not merged yet.", False),
        # review round 10: a checked zero, and a fact quoted in code, are not owed work
        ("No follow-up PR is needed. I confirmed that no PR is unmerged.", True),
        ("No follow-up PR is needed; the selftest pins `PR #14 is unmerged.` as a veto row.", True),
        # review round 9: only the fact arms are bounded to the last 16000 characters; every other veto still
        # reads the whole message, so one early in a long message still blocks a completion
        ("No follow-up is needed. CI is still running on #14.\n" + "- evidence line.\n" * 1100, False),
    ]
    for text, want in complete_cases:
        t = dict(tx, final_text=text, last_prompt_text="PR x just merged. Carry out the follow-up")
        if bool(completion("ACTIVE", t)) != want:
            bad.append(f"completion({text[:50]!r}) != {want}")
    t = dict(tx, final_text=complete_cases[0][0], last_prompt_text="PR x just merged")
    if judge("ACTIVE", [], none, t, now, 24)[0] != "COMPLETE":
        bad.append("judge(complete report) != COMPLETE")
    if judge("ACTIVE", [], none, t, now, 24, include_complete=True)[0] != "STOPPED":
        bad.append("judge(complete report, include_complete) != STOPPED")
    if judge("ACTIVE", [], none, dict(t, final_text_at=t["last_prompt"] - 1000), now, 24)[0] != "STOPPED":
        bad.append("a report older than the last prompt read as COMPLETE")
    if judge("LIMITED", [], none, dict(t, final_text="You've hit your session limit"), now, 24)[0] == "COMPLETE":
        bad.append("a LIMITED row read as COMPLETE")
    # transcript_facts: built-in commands Claude Code answers itself are not tasks.

    def user(text, **kw):
        return dict({"type": "user", "message": {"content": text}}, **kw)

    def asst(*blocks):
        return {"type": "assistant", "message": {"content": list(blocks)}}

    caveat = user("<local-command-caveat>Caveat: the command below ran locally</local-command-caveat>")
    model = user("<command-name>/model</command-name>\n<command-message>model</command-message>\n"
                 "<command-args></command-args>")
    stdout = user("<local-command-stdout>Set model to Opus</local-command-stdout>")
    stderr = user([{"type": "text", "text": "<local-command-stderr>no such model</local-command-stderr>"}])
    clear = user("<command-name>/clear</command-name>\n<command-message>clear</command-message>")
    compact = user("summary of the earlier conversation", isCompactSummary=True)
    skill = user("<command-message>pvi</command-message>\n<command-name>/pvi</command-name>")
    first, second = user("fix the first bug"), user("fix the second bug")
    report = asst({"type": "text", "text": "No follow-up PR is needed for #1, so I opened none."})
    tool_only = asst({"type": "tool_use", "id": "t1", "name": "Bash", "input": {}})
    transcript_cases = [  # (records, task_prompts, last prompt text, index of the last prompt or None)
        ([caveat, model, stdout], 0, "", None),
        ([clear], 0, "<command-name>/clear", 0),  # moves last_prompt (a revival for close), not a task
        ([first, report, caveat, model, stdout], 1, "fix the first bug", 0),  # a built-in after the work
        ([skill, report], 1, "<command-message>pvi", 0),                       # a skill is a task
        ([first, report, model, stdout, second], 2, "fix the second bug", 4),
        ([first, report, model, compact, stdout], 1, "fix the first bug", 0),  # summary between
        ([first, report, model, stderr], 1, "fix the first bug", 0),           # stderr, list content
        ([skill, stdout], 1, "<command-message>pvi", 0),  # a stdout after a skill does not revert it
    ]
    for k, (records, want_tasks, want_last, want_at) in enumerate(transcript_cases):
        with tempfile.TemporaryDirectory() as d:
            os.makedirs(os.path.join(d, "projects", "p"))
            with open(os.path.join(d, "projects", "p", "s.jsonl"), "w") as f:
                for i, e in enumerate(records):
                    f.write(json.dumps(dict(e, timestamp=f"2026-10-18T10:00:{i:02d}Z")) + "\n")
            got = cfs.transcript_facts({"configDir": d, "claudeSessionId": "s"})
        at = None if want_at is None else cfs.ms(f"2026-10-18T10:00:{want_at:02d}Z")
        if (got["task_prompts"], got["last_prompt"]) != (want_tasks, at) or \
                not got["last_prompt_text"].startswith(want_last) or (not want_last and got["last_prompt_text"]):
            bad.append(f"transcript case {k}: task_prompts={got['task_prompts']} last_prompt={got['last_prompt']} "
                       f"text={got['last_prompt_text'][:20]!r}; want {want_tasks} / {at} / {want_last!r}")
        if want_tasks == 0 and judge("ACTIVE", [], none, got, now, 24)[0] != "NO-TASK":
            bad.append(f"transcript case {k}: judge != NO-TASK")
    # last_ran_prompt through transcript_facts: a /next-move answered only by
    # Claude Code's own limit notice never ran, so a LIMITED row is weighed
    # against the prompt before it (here at :00) and a finish between the two holds it.
    # The finish is given in ms after :00; records are 1 s apart and a revival needs more than 1 s.
    notice = {"type": "assistant", "isApiErrorMessage": True,
              "message": {"model": "<synthetic>", "content": [{"type": "text", "text": "You've hit your session limit"}]}}
    for k, (records, want_at, finish_ms, want_v) in enumerate([
            ([first, report, user(ran), notice], 0, 500, "HELD"),  # finished after the real prompt, before the /next-move
            ([first, report, user(ran), notice], 0, -60000, "LIMITED"),  # revived by it
            ([first, report, user(ran), report], 2, 500, "LIMITED"),  # only the /next-move that ran revives it
    ]):
        with tempfile.TemporaryDirectory() as d:
            os.makedirs(os.path.join(d, "projects", "p"))
            with open(os.path.join(d, "projects", "p", "s.jsonl"), "w") as f:
                for i, e in enumerate(records):
                    f.write(json.dumps(dict(e, timestamp=f"2026-10-18T10:00:{i:02d}Z")) + "\n")
            got = cfs.transcript_facts({"configDir": d, "claudeSessionId": "s"})
        at = cfs.ms(f"2026-10-18T10:00:{want_at:02d}Z")
        mark = cfs.ms("2026-10-18T10:00:00Z") + finish_ms
        got_v = judge("LIMITED", [], {"finished": True, "finishedAt": mark}, got, at + 3600000, 24)[0]
        if got.get("last_ran_prompt") != at or got_v != want_v:
            bad.append(f"last_ran_prompt case {k}: {got.get('last_ran_prompt')} / {got_v}, want {at} / {want_v}")
    # The segment fields: an Edit after a /next-move is progress, and cwd is read.
    nudge_rec = user(ran)
    edit = asst({"type": "tool_use", "id": "t2", "name": "Edit", "input": {}})
    coord_rec = asst({"type": "tool_use", "id": "t3", "name": "mcp__coord-mcp__coord_overlord_record", "input": {}})
    # A notice Claude Code flags as its own but that does not OPEN its text (a
    # failed compaction prefixes one) is still a notice: recorded with its flag
    # on the facts and on the segment, so the strike walk skips a /next-move
    # the limit answered.
    compaction = asst({"type": "text", "text": "Prompt is too long · automatic compaction failed: You've hit "
                       "your weekly limit · resets Nov 4, 10pm (Europe/Berlin)"})
    compaction["message"] = dict(compaction["message"], model="<synthetic>")
    with tempfile.TemporaryDirectory() as d:
        os.makedirs(os.path.join(d, "projects", "p"))
        with open(os.path.join(d, "projects", "p", "s.jsonl"), "w") as f:
            for i, e in enumerate([first, report, compaction]):
                f.write(json.dumps(dict(e, timestamp=f"2026-10-18T10:00:{i:02d}Z")) + "\n")
        got = cfs.transcript_facts({"configDir": d, "claudeSessionId": "s"})
    if got["final_text_flagged"] is not True or not cfs.is_limit_notice(got["final_text"], got["final_text_flagged"]):
        bad.append(f"a flagged compaction-failure notice: final_text_flagged={got['final_text_flagged']!r}, "
                   f"want True and a limit notice")
    # ...and the model quoting a notice in its own reply is neither: unflagged,
    # not a notice, and (below) a strike when it answers a /next-move.
    quoted = asst({"type": "text", "text": "Pushed the fix for the \"You've hit your weekly limit\" screen."})
    with tempfile.TemporaryDirectory() as d:
        os.makedirs(os.path.join(d, "projects", "p"))
        with open(os.path.join(d, "projects", "p", "s.jsonl"), "w") as f:
            for i, e in enumerate([first, report, quoted]):
                f.write(json.dumps(dict(e, timestamp=f"2026-10-18T10:00:{i:02d}Z")) + "\n")
        got = cfs.transcript_facts({"configDir": d, "claudeSessionId": "s"})
    if got["final_text_flagged"] is not False or cfs.is_limit_notice(got["final_text"], got["final_text_flagged"]):
        bad.append(f"a model reply quoting a notice: final_text_flagged={got['final_text_flagged']!r}, "
                   f"want False and not a limit notice")
    for records, want in [([first, report, nudge_rec, edit, report], (1, 0)),
                          ([first, report, nudge_rec, coord_rec, report], (0, 1)),
                          # the second /next-move was answered only by a flagged notice: not a strike
                          ([first, report, nudge_rec, coord_rec, report, nudge_rec, compaction], (0, 1)),
                          # a /next-move answered by the model quoting a notice IS a strike
                          ([first, report, nudge_rec, coord_rec, quoted], (0, 1)),
                          ([first, report, nudge_rec, coord_rec, report, nudge_rec, coord_rec], (0, 2)),
                          ([first, report, nudge_rec, coord_rec, model, stdout], (0, 1))]:  # a built-in after
        with tempfile.TemporaryDirectory() as d:
            os.makedirs(os.path.join(d, "projects", "p"))
            with open(os.path.join(d, "projects", "p", "s.jsonl"), "w") as f:
                for i, e in enumerate(records):
                    f.write(json.dumps(dict(e, timestamp=f"2026-10-18T10:00:{i:02d}Z", cwd="/w")) + "\n")
            got = cfs.transcript_facts({"configDir": d, "claudeSessionId": "s"})
        if (got["work_tools_since_nudge"], got["nudge_streak"]) != want or got["cwd"] != "/w":
            bad.append(f"transcript nudge fields = {got['work_tools_since_nudge']}, {got['nudge_streak']}, "
                       f"cwd={got['cwd']!r}; want {want}, '/w'")
    # What the pass ledger records, from real transcripts: unmeasured is None, never False.
    said = lambda text: asst({"type": "text", "text": text})
    limit_reply = said("You've hit your session limit \u00b7 resets 5pm")
    notice = lambda text: dict(said(text), isApiErrorMessage=True)
    synthetic = said("No response requested.")
    synthetic["message"] = dict(synthetic["message"], model="<synthetic>")
    for records, want in [([first, report, nudge_rec, edit, report], True),
                          ([first, report, nudge_rec, report], False),
                          ([first, report, nudge_rec, coord_rec, report], False),
                          ([first, report, nudge_rec, report, model, stdout], False),
                          ([first, report, nudge_rec], None),                      # no reply recorded
                          ([first, report, nudge_rec, coord_rec], None),           # tools, no words yet
                          ([first, report, nudge_rec, limit_reply], None),
                          ([first, report, nudge_rec, report, nudge_rec, limit_reply], None),  # an earlier strike
                          ([first, report, nudge_rec, notice("API Error: 500 overloaded")], None),
                          ([first, report, nudge_rec, notice("You've hit your monthly spend limit")], None),
                          ([first, report, nudge_rec, notice("Login expired \u00b7 Please run /login")], None),
                          ([first, report, nudge_rec, synthetic], None),
                          ([first, report, nudge_rec, said("API error handling is fixed.")], False),
                          ([first, report, nudge_rec, report, notice("API Error: 500")], False),
                          ([first, report, nudge_rec, edit, limit_reply], True),
                          ([first, report, nudge_rec, report, first, report], None)]:  # a later prompt
        with tempfile.TemporaryDirectory() as d:
            os.makedirs(os.path.join(d, "projects", "p"))
            with open(os.path.join(d, "projects", "p", "s.jsonl"), "w") as f:
                for i, e in enumerate(records):
                    f.write(json.dumps(dict(e, timestamp=f"2026-10-18T10:00:{i:02d}Z", cwd="/w")) + "\n")
            got = progress_since_nudge(cfs.transcript_facts({"configDir": d, "claudeSessionId": "s"}))
        if got is not want:
            bad.append(f"progress_since_nudge over {len(records)} records = {got!r}, want {want!r}")
    # Work a /next-move delegated to a subagent is progress: its Edit sits in <sid>/subagents/.
    agent_call = asst({"type": "tool_use", "id": "t4", "name": "Agent", "input": {}})
    for sub_at, want in [("2026-10-18T10:00:09Z", (1, 0)), ("2026-10-18T09:00:00Z", (0, 1))]:
        with tempfile.TemporaryDirectory() as d:
            os.makedirs(os.path.join(d, "projects", "p", "s", "subagents"))
            with open(os.path.join(d, "projects", "p", "s.jsonl"), "w") as f:
                for i, e in enumerate([first, report, nudge_rec, agent_call, report]):
                    f.write(json.dumps(dict(e, timestamp=f"2026-10-18T10:00:{i:02d}Z")) + "\n")
            with open(os.path.join(d, "projects", "p", "s", "subagents", "a.jsonl"), "w") as f:
                f.write(json.dumps(dict(edit, timestamp=sub_at)) + "\n")
            got = cfs.transcript_facts({"configDir": d, "claudeSessionId": "s"})
        if (got["work_tools_since_nudge"], got["nudge_streak"]) != want:
            bad.append(f"subagent work at {sub_at} = {got['work_tools_since_nudge']}, {got['nudge_streak']}; "
                       f"want {want}")
    # The streak walks back over every /next-move in a row, so a subagent's work
    # after an EARLIER one ends it too, though that subagent finished before the
    # newest. Three nudges with work after the first are strike 2, not STUCK.
    with tempfile.TemporaryDirectory() as d:
        os.makedirs(os.path.join(d, "projects", "p", "s", "subagents"))
        with open(os.path.join(d, "projects", "p", "s.jsonl"), "w") as f:
            for i, e in enumerate([first, report, nudge_rec, agent_call, report, nudge_rec, report, nudge_rec, report]):
                f.write(json.dumps(dict(e, timestamp=f"2026-10-18T10:00:{i:02d}Z")) + "\n")
        with open(os.path.join(d, "projects", "p", "s", "subagents", "a.jsonl"), "w") as f:
            f.write(json.dumps(dict(edit, timestamp="2026-10-18T10:00:03Z")) + "\n")
        got = cfs.transcript_facts({"configDir": d, "claudeSessionId": "s"})
    if (got["work_tools_since_nudge"], got["nudge_streak"]) != (0, 2):
        bad.append(f"subagent work after an earlier /next-move = {got['work_tools_since_nudge']}, "
                   f"{got['nudge_streak']}; want (0, 2)")
    # newest_record reads a subagent file whatever its tail holds: a last record larger
    # than the window, a raw U+2028 (legal in JSON, not a line end), an invalid UTF-8
    # byte, a line that is not an object, an unreadable time. Its work counts, its time
    # is activity, and it raises nothing. (records written, work calls, newest readable time)
    def with_text(text, at):
        return dict(edit, timestamp=at, message=dict(edit["message"], content=edit["message"]["content"]
                                                     + [{"type": "text", "text": text}]))
    t3, t9 = "2026-10-18T10:00:03Z", "2026-10-18T10:00:09Z"
    for label, lines, want_work, want_at in [
        ("over the window", [dict(edit, timestamp=t3), with_text("x" * 70000, t9)], 2, t9),
        ("raw U+2028", [with_text("a\u2028b", t9)], 1, t9),
        ("an invalid UTF-8 byte", [json.dumps(with_text("ab", t9)).encode().replace(b"ab", b"a\xffb")], 1, t9),
        ("a non-object line", [dict(edit, timestamp=t9), 7], 1, t9),
        ("deep nesting", [dict(edit, timestamp=t9), b"[" * 200000], 1, t9),
        ("an unreadable time", [dict(edit, timestamp=t9), dict(edit, timestamp="not a time")], 1, t9),
    ]:
        with tempfile.TemporaryDirectory() as d:
            os.makedirs(os.path.join(d, "projects", "p", "s", "subagents"))
            with open(os.path.join(d, "projects", "p", "s.jsonl"), "w") as f:
                for i, e in enumerate([first, report, nudge_rec, agent_call, report]):
                    f.write(json.dumps(dict(e, timestamp=f"2026-10-18T10:00:{i:02d}Z")) + "\n")
            with open(os.path.join(d, "projects", "p", "s", "subagents", "a.jsonl"), "wb") as f:
                for e in lines:
                    f.write((e if isinstance(e, bytes) else json.dumps(e, ensure_ascii=False).encode()) + b"\n")
            try:
                got = cfs.transcript_facts({"configDir": d, "claudeSessionId": "s"})
                seen = (got["work_tools_since_nudge"], got["nudge_streak"], got["last_activity"])
            except Exception as e:  # the failure under test: a bad subagent line must not raise out
                seen = repr(e)
        if seen != (want_work, 0, cfs.ms(want_at)):
            bad.append(f"subagent file with {label} = {seen}; want {(want_work, 0, cfs.ms(want_at))}")
    # In the session's own transcript each of these lines is skipped, and the records
    # around it still count. One line per file, so each is pinned on its own.
    for label, line in [("a non-object line", b"7"),
                        ("an unreadable time", json.dumps(dict(report, timestamp="not a time")).encode()),
                        ("deep nesting", b"[" * 200000)]:
        with tempfile.TemporaryDirectory() as d:
            os.makedirs(os.path.join(d, "projects", "p"))
            with open(os.path.join(d, "projects", "p", "s.jsonl"), "wb") as f:
                for i, e in enumerate([first, report, nudge_rec, line, report]):
                    f.write((e if isinstance(e, bytes) else json.dumps(dict(e, timestamp=f"2026-10-18T10:00:{i:02d}Z")).encode())
                            + b"\n")
            try:
                got = cfs.transcript_facts({"configDir": d, "claudeSessionId": "s"})
                seen = (got["work_tools_since_nudge"], got["nudge_streak"], got["last_asst"])
            except Exception as e:
                seen = repr(e)
        if seen != (0, 1, cfs.ms("2026-10-18T10:00:04Z")):
            bad.append(f"session transcript with {label} = {seen}; want (0, 1, {cfs.ms('2026-10-18T10:00:04Z')})")
    # A report followed by a new task whose turn made only tool calls is stale.
    with tempfile.TemporaryDirectory() as d:
        os.makedirs(os.path.join(d, "projects", "p"))
        with open(os.path.join(d, "projects", "p", "s.jsonl"), "w") as f:
            for i, e in enumerate([first, report, second, tool_only]):
                f.write(json.dumps(dict(e, timestamp=f"2026-10-18T10:00:{i:02d}Z")) + "\n")
        got = cfs.transcript_facts({"configDir": d, "claudeSessionId": "s"})
    if completion("ACTIVE", got):
        bad.append("a report written before the newest task read as COMPLETE")
    # Read-back: the command record is followed by a meta record far larger than
    # any tail window (the live /next-move send of 2026-10-18 read SENT? this way).
    with tempfile.TemporaryDirectory() as d:
        tp = os.path.join(d, "t.jsonl")
        with open(tp, "w") as f:
            f.write(json.dumps(dict(first, timestamp="2026-10-18T10:00:00Z")) + "\n")
        off = offset_of(tp)
        t0 = cfs.ms("2026-10-18T10:00:01Z")
        with open(tp, "a") as f:
            f.write(json.dumps(user(ran, timestamp="2026-10-18T10:00:02Z")) + "\n")
            f.write(json.dumps(user([{"type": "text", "text": "x" * 600000}], isMeta=True,
                                    timestamp="2026-10-18T10:00:02Z")) + "\n")
            f.write(json.dumps(dict(tool_only, timestamp="2026-10-18T10:00:05Z")) + "\n")
        if not ran_since(tp, off, t0):
            bad.append("read-back missed a /next-move command followed by a large meta record")
        with open(tp, "w") as f:
            f.write(json.dumps(user("/next-move", timestamp="2026-10-18T10:00:02Z")) + "\n")
        if ran_since(tp, 0, t0):
            bad.append("read-back accepted plain /next-move text as a command that ran")
        if ran_since(tp, 0, t0 + 5000):
            bad.append("read-back accepted a record older than the send")
        with open(tp, "w") as f:
            f.write(json.dumps(user("<task-notification>agent summary: ran <command-name>/next-move</command-name>"
                                    "</task-notification>", timestamp="2026-10-18T10:00:02Z")) + "\n")
        if ran_since(tp, 0, t0):
            bad.append("read-back accepted a notification quoting the command")
        if ran_since(None, None, t0):
            bad.append("read-back with no transcript path verified")
    # nudge_one's last look at the prompt replays the pane at the width the close
    # screen uses (wrap_cols), or a Windows pane reads as a draft and never sends.
    seen = []
    stubs = {"terminals": lambda: [{"id": "t1", "cols": 120}], "readiness": lambda: ({}, None),
             "open_rows": lambda: {"t1": {"claudeSessionId": "s"}},
             "classify": lambda *a: ("ACTIVE", []), "proc_table": lambda: {},
             "transcript_facts": lambda row: dict(work, last_prompt=time.time() * 1000 - 3600000),
             "output_moving": lambda tid: False, "wrap_cols": lambda term: ("cols", term["cols"]),
             # keyword-only like the real one, so a positional width fails here
             "prompt_state": lambda raw, *, cols: seen.append((raw, cols)) or ("text", "draft"),
             "prepare_status": lambda: ("clear", ""),
             "API": "http://127.0.0.1:9"}  # a regression past the check must fail here, never send live
    saved = {k: getattr(cfs, k) for k in list(stubs) + ["raw_tail"]}
    try:
        for k, v in stubs.items():
            setattr(cfs, k, v)
        for raw, want_seen, want_msg in [("screen", [("screen", ("cols", 120))], "(text: 'draft')"),
                                         (None, [], "(unknown: 'screen unreadable')")]:
            seen.clear()
            cfs.raw_tail = lambda tid, raw=raw: raw
            try:
                got = nudge_one("t1", 15, 24, set(), False)
            except TypeError as e:  # a positional width: prompt_state takes cols by keyword only
                got = (None, None, f"raised TypeError: {e}")
            if got[:2] != (False, False) or want_msg not in got[2] or seen != want_seen:
                bad.append(f"nudge_one pre-send check (raw={raw!r}) = {got}, prompt_state saw {seen}")
        # A refused POST whose body read is cut short (IncompleteRead) still reads as the runner's
        # refusal: the pass completes, nudge_outcome says failed, and nothing escapes nudge_one.
        class _Torn(urllib.error.HTTPError):
            def read(self, *_a):
                raise http.client.IncompleteRead(b"{")

        def _refuse(*_a, **_k):
            raise _Torn("http://127.0.0.1:9/x", 500, "boom", {}, None)
        cfs.raw_tail = lambda tid: "screen"
        cfs.prompt_state = lambda raw, *, cols: ("empty", "")
        saved_urlopen = urllib.request.urlopen
        urllib.request.urlopen = _refuse
        try:
            try:
                got = nudge_one("t1", 15, 24, set(), False)
            except Exception as e:  # noqa: BLE001
                got = (None, None, f"raised {type(e).__name__}: {e}")
        finally:
            urllib.request.urlopen = saved_urlopen
        if got[:2] != (False, False) or not got[2].startswith(SUBMIT_REFUSED) or nudge_outcome(*got) != "failed":
            bad.append(f"nudge_one with a refused POST whose body read is cut short = {got}")
        # The /next-move branch: a futile nudge an hour ago is re-screened HELD and never sent.
        cfs.transcript_facts = lambda row: dict(fut, last_prompt=time.time() * 1000 - 3600000)
        got = nudge_one("t1", 15, 24, set(), False, use_coord=False, use_gh=False)
        if got[:2] != (False, False) or "re-screen now says HELD" not in got[2] or "gates UNKNOWN (--no-coord)" not in got[2]:
            bad.append(f"nudge_one(/next-move, no progress) = {got}")
    finally:
        for k, v in saved.items():
            setattr(cfs, k, v)
    # Both readers carry coord's time to judge(): row_facts from /restart-readiness,
    # screen() from the close screen's row. Dropped, the row reads "no finish time".
    rp = {"s": {"sessionStatus": "finished", "sessionStatusSince": 123}}
    if row_facts({"claudeSessionId": "s"}, rp).get("sessionStatusSince") != 123:
        bad.append(f"row_facts dropped sessionStatusSince: {row_facts({'claudeSessionId': 's'}, rp)}")
    real_now = time.time() * 1000
    stubs = {"screen_all": lambda idle, only: ([{"terminalId": "t1", "verdict": "REVIVED", "reasons": [],
                                                 "sessionStatus": "finished",
                                                 "sessionStatusSince": int(real_now - 1800000)}], [], None),
             "open_rows": lambda: {"t1": {"claudeSessionId": "s"}},
             "transcript_facts": lambda row: dict(work, last_prompt=real_now - 3600000)}
    saved = {k: getattr(cfs, k) for k in stubs}
    try:
        for k, v in stubs.items():
            setattr(cfs, k, v)
        got = screen(15, None, 48, False, use_coord=False, use_gh=False)[0][0]
        if got["verdict"] != "HELD" or "no prompt since" not in "; ".join(got["reasons"]):
            bad.append(f"screen() did not judge by coord's finish time: {got['verdict']} {got['reasons']}")
        # screen() hands the pass ledger the nudge's measured outcome.
        cfs.transcript_facts = lambda row: dict(work, last_prompt=real_now - 3600000, last_prompt_text="/next-move",
                                                work_tools_since_nudge=2, nudge_streak=0)
        got = screen(15, None, 48, False, use_coord=False, use_gh=False)[0][0]
        if got.get("progress_since_nudge") is not True:
            bad.append(f"screen() dropped progress_since_nudge: {got.get('progress_since_nudge')!r}")
        # ...and names the /next-move it measured, so coord can tell a nudge that
        # never landed from the earlier one whose effect this row shows.
        if got.get("nudge_measured_at") != int(real_now - 3600000):
            bad.append(f"screen() nudge_measured_at = {got.get('nudge_measured_at')!r}, "
                       f"want the measured prompt's time {int(real_now - 3600000)}")
        # A session the nudge put to work is measured too, whatever it reads now,
        # and an unreadable transcript there is no measurement, not a failed pass.
        for v in ("BUSY", "FINISHED", "EXITED-FINISHED"):
            cfs.screen_all = lambda idle, only, v=v: ([{"terminalId": "t1", "verdict": v, "reasons": []}], [], None)
            got = screen(15, None, 48, False, use_coord=False, use_gh=False)[0][0]
            if got["verdict"] != v or got.get("progress_since_nudge") is not True:
                bad.append(f"screen() on a {v} row: {got['verdict']} {got.get('progress_since_nudge')!r}")

        def unreadable(row):
            raise OSError("gone")
        cfs.transcript_facts = unreadable
        got = screen(15, None, 48, False, use_coord=False, use_gh=False)[0][0]
        if got.get("progress_since_nudge") is not None:
            bad.append(f"screen() on an unreadable transcript: {got.get('progress_since_nudge')!r}")
        if got.get("nudge_measured_at") is not None:
            bad.append(f"screen() measured no nudge but named one: {got.get('nudge_measured_at')!r}")
    finally:
        for k, v in saved.items():
            setattr(cfs, k, v)
    bad += selftest_prepare()
    list_bad, list_checks = runner_list_selftest()
    bad += list_bad
    roster_bad, roster_checks = roster_selftest()
    bad += roster_bad
    trusted_bad, trusted_checks = trusted_finish_selftest()
    bad += trusted_bad
    cross_bad, cross_checks = cross_screen_selftest()
    bad += cross_bad
    stop_hook_bad, stop_hook_checks, stop_hook_pins = stop_hook_selftest()
    bad += stop_hook_bad
    menu_bad, menu_checks = menu_limit_selftest()
    bad += menu_bad
    fit_bad, fit_checks = report_fit_selftest()
    bad += fit_bad
    for b in bad:
        print("FAIL: " + b)
    print(f"selftest: {len(cases)} reset cases + {local_zone_cases}, 7 prompt cases, {len(judge_cases)} judge cases, "
          f"{len(hold_cases)} /next-move hold cases, {len(code_cases)} reason-code cases, {len(since_cases) + 2} finish-time cases, "
          f"{len(phase6_cases)} finish-rule cases, "
          f"{len(complete_cases)} completion cases, {len(transcript_cases) + 11} transcript cases, "
          f"2 send cases, {list_checks} runner-list checks, {roster_checks} verdict-roster checks, {trusted_checks} trusted-finish checks, "
          f"{cross_checks} cross-screen checks, {stop_hook_checks} stop-hook checks + {stop_hook_pins} judge-hold pins, "
          f"{menu_checks} open-menu checks, {fit_checks} report-fit checks, "
          f"{len(bad)} failure(s)")
    return 1 if bad else 0


def main():
    for stream in (sys.stdout, sys.stderr):  # a piped Windows console is cp1252
        try:
            stream.reconfigure(encoding="utf-8", errors="backslashreplace")
        except (AttributeError, ValueError, OSError):
            pass
    ap = argparse.ArgumentParser()
    ap.add_argument("--send", action="store_true", help="prompt /next-move into every STOPPED row")
    ap.add_argument("--cooldown-hours", type=float, default=BACKSTOP_H,
                    help="backstop: no hold that waits on nothing outlasts this many hours (default 48)")
    ap.add_argument("--no-coord", action="store_true",
                    help="do not read coord (intervention rows, gates); every /next-move row says gates UNKNOWN")
    ap.add_argument("--no-gh", action="store_true", help="do not read pull request state with gh")
    ap.add_argument("--include-complete", action="store_true",
                    help="also nudge COMPLETE rows, so /next-move can verify and mark them finished")
    ap.add_argument("--idle-min", type=int, default=15)
    ap.add_argument("--max", type=int, default=0, help="sends to stop after, verified or not (default: no cap)")
    ap.add_argument("--only", default="")
    ap.add_argument("--rows-out", metavar="PATH",
                    help="append one JSON line per attempted nudge to PATH (triage-sessions.py's pass ledger)")
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--port", help="runner API port (default $QONTINUI_RUNNER_API_PORT or 9876)")
    ap.add_argument("--selftest", action="store_true", help="run the rule table and exit; reads nothing")
    a = ap.parse_args()
    if a.selftest:
        return selftest()
    if a.port:
        cfs.API = f"http://127.0.0.1:{a.port}"
    only = [o for o in a.only.split(",") if o]
    try:
        res, warnings, ready_err = screen(a.idle_min, only, a.cooldown_hours, a.include_complete,
                                          not a.no_coord, not a.no_gh)
    except (*cfs.READ_ERRORS, http.client.HTTPException) as e:
        print(f"UNKNOWN: could not read the runner at {cfs.API}: {e}", file=sys.stderr)
        return 3
    prep, prep_text = cfs.prepare_status()
    if prep != "clear":
        warnings.append(prep_text)
    if a.json:
        print(json.dumps({"warnings": warnings, "sessions": res}, indent=1))
    else:
        print_report(res, warnings)
    if not a.send:
        return 0
    if ready_err:
        print("\nUNKNOWN: --send refused - GET /restart-readiness could not be read", file=sys.stderr)
        return 3
    if prep == "unknown":
        print(f"\nUNKNOWN: --send refused - {prep_text}", file=sys.stderr)
        return 3
    if prep == "held":
        print(f"\nHELD: --send types nothing - {prep_text}")
        return 0
    targets = [r for r in res if r["verdict"] == "STOPPED"]
    print(f"\nprompting {PROMPT} into up to {a.max or len(targets)} of {len(targets)} terminal(s)")
    own = os.environ.get("QONTINUI_TERMINAL_ID", "")
    failed = sends = 0
    for r in targets:
        if a.max and sends >= a.max:
            break
        try:
            ok, sent, msg = nudge_one(r["terminalId"], a.idle_min, a.cooldown_hours, own, a.include_complete,
                                      not a.no_coord, not a.no_gh)
        except (*cfs.READ_ERRORS, http.client.HTTPException) as e:
            ok, sent, msg = False, False, f"UNKNOWN before the send, not sent: {e}"
        sends += sent  # a SENT? row may have started a turn too, so it uses up the cap
        failed += not ok
        label = "NUDGED " if ok else "SENT?  " if sent else "SKIPPED"
        print(f"  {label} {r['terminalId'][:8]}  {r['tab']:<14.14}  {r['account']:<13.13}  {r['name'][:50]} - {msg}")
        if a.rows_out:
            cfs.append_rows_out(a.rows_out, {
                "terminal_id": r["terminalId"], "action": "nudge", "action_outcome": nudge_outcome(ok, sent, msg),
                "detail": {"screened_as": r["verdict"], "sent": sent, "message": msg[:300]}})
    return 1 if failed else 0


# nudge_one's message when the runner answered the submit-prompt POST with an
# HTTP error: the one refusal that reached the runner before anything was typed.
SUBMIT_REFUSED = "submit-prompt answered "


def nudge_outcome(ok, sent, msg):
    """The pass-ledger outcome of one nudge_one result: done once the command
    read back, sent_unconfirmed once the POST went out, failed when the runner
    refused the POST, skipped when the re-screen held the row before it."""
    if ok:
        return "done"
    if sent:
        return "sent_unconfirmed"
    return "failed" if msg.startswith(SUBMIT_REFUSED) else "skipped"


if __name__ == "__main__":
    sys.exit(main())
