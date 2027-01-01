#!/usr/bin/env python3
"""Triage every runner terminal session in one pass: close the finished ones,
hand the usage-limited ones to another account, name the unnamed ones, trim
each page's grid, nudge the stopped ones.

Usage: triage-sessions.py [--act] [--skip STEP[,STEP..]] [--max-name N]
                          [--max-nudge N] [--name-timeout S] [--idle-min N]
                          [--cooldown-hours H]
                          [--only ID[,ID..]] [--tab NAME ...] [--port N]
       triage-sessions.py --selftest

STEP is close, limit, name, layout or nudge. Without --act every step reports what it
would do and changes nothing.

--tab NAME (repeatable) limits every step to the sessions in the Terminal-page
tab of that name, matched whole and case-insensitively. Every tab carrying the
name is included, so two tabs both named "infra" are both triaged. The tab
names are read from the runner webview's page list; a name no tab carries is
refused (exit 2) rather than skipped, as is a blank name, and an unreadable
page list for the runner on --port is UNKNOWN (exit 3). With --only as well, a terminal must satisfy both. With --act the steps run in this order:

  close   On a runner that decides about its finished sessions itself
          (GET /sessions/closing), runner-closing.py: its list and, with --act,
          the closes it agrees to. On an older one
          close-finished-sessions.py --close: closes that script's CLOSABLE
          tabs, FINISHED (a session coord reads finished) and EXITED-FINISHED,
          each re-screened and read back by that script. The report predicts
          from the same set, read off the same screen. Then, in every mode,
          the finished rows a screen rule holds, with their finish_stranded
          code (cfs.print_stranded).
  limit   for each LIMITED session (stopped by an account usage limit): type
          /next-move. It reaches the exhausted account, Claude prints its limit
          message, and the runner resumes the session in a new pane under
          another account and closes this one (HANDED). Every session parked on
          Claude's open usage-limit menu gets Esc first, whether or not its
          transcript carries a limit message (a background subagent's limit
          carries none; a row whose reset passed carries one), which can let
          Claude print that message. When the runner then moves
          it, the row reads HANDED; when its pane closes with the session
          nowhere, GONE; nothing is typed either way (hand_off_limited). A
          pane the runner does not move, whose menu is still open, gets the
          menu's "Wait here, then continue automatically" option instead of a
          second Esc, so Claude resumes it at the reset (WAITING). When no
          account has headroom (account_headroom), the open menu gets that
          option at once, with no Esc and no wait for a hand-off.
  name    for each STOPPED session with no /rename title: type /name, which
          names the session itself (it queues /rename into its own pane), and
          read the title back from the transcript. When /name could not queue
          it, type the `/rename <name>` line its reply printed. Only STOPPED rows this run will also nudge
          are named (none under --skip nudge, at most --max-nudge), because a
          prompt changes the verdict the screens read: a finished session would
          read REVIVED, a /next-move hold would be lost, and an
          un-nudged session's "work remains" message would be replaced.
  layout  runner-layout.py fit --trim-only over every page (under --only or
          --tab, the pages holding those terminals): shrinks each grid to fit its
          remaining tabs, since a runner older than auto-trim grows a grid by
          itself but never shrinks one. A page in tmux work mode is skipped, not re-gridded, and
          so is a page whose runner reports it chose the layout itself (it
          trims those on close) or that the operator chose (layoutOrigin).
          Without --act the preview passes the close step's would-close
          terminals as --assume-closed (layout_argv), so it names the trims an
          act pass makes after its closes; none when the close step is skipped.
  nudge   nudge-stopped-sessions.py --send: types /next-move into each STOPPED
          row. A session named in this run just finished a turn, so it reads
          BUSY to the idle floor; it is nudged in a second pass limited to the
          named rows with the idle floor off (every other check still runs).
          STUCK rows, and HELD rows carrying a finish_stranded code, are
          listed and never nudged (operator_rows). A finish the session's own
          record contradicts (CONTRADICTED) is listed and nudged, so /next-move
          reconciles it.

While an operator restart prepare is `preparing` or `ready`, limit, name and
nudge are held (typing_steps_held) and an unreadable restart_prep refuses --act.

After typing into a pane (/name, /next-move) the script watches it. A prompt
that reaches an exhausted account makes the runner move the session to another
account: HANDED once a new pane holds the same session. A usage-limit menu
the runner leaves open gets its "Wait here, then continue automatically"
option, chosen by its text and never by its number (choose_wait): WAITING once
Claude's limit-wait banner shows, SENT? when the menu closed and no banner can
be read. A menu with no such row on screen is dismissed with Esc instead
(FAILED). A session that answers "Unknown command:
/next-move" is asked to run the command from qontinui-claude-config
origin/main (REDIRECT).

Reuses nudge-stopped-sessions.py's screen and guarded send, and calls the three
helpers beside this file for their steps, so each keeps its own re-screen and
read-back. Stdlib only. The command /triage-sessions documents it.

Every run that screened the runner records one pass in coord's overlord pass
ledger: the run (port, runner build, scope, mode, skipped steps, step counts,
the verdict histogram, the blob shas of these scripts) and one row per
screened terminal (its screen and final verdicts, its reasons and their stable
codes, and the action a step took with its outcome). Under --act each helper writes its acted rows to
a --rows-out file this script merges; nothing is parsed from their output. The
write goes through the session's own coord door (nudge-stopped-sessions.py
coord_call); when that door did not carry it (the runner proxy refused the
tool or the nonce, nothing listened, or this session has none provisioned),
it goes to coord's /mcp door with a device JWT ($COORD_DEVICE_JWT, then
~/.qontinui/coord-device-jwt, an expired one skipped; no redirect followed). The pass is read back by
its pass_id and its row count compared, and the run ends with
"ledger: recorded pass <id> (<n> rows, read back)" or "ledger UNKNOWN: <why>".
The ledger never changes the exit code.

--act takes an exclusive lock on ~/.qontinui/triage-sessions.<port>.lock for
the whole run (fcntl.flock; msvcrt.locking on Windows), so one acting pass at
a time types into a runner. The kernel releases it when the holder exits, so
there is no stale lock to take over. A report pass takes no lock.

Exit codes: 0 every step done (or nothing to do), 1 some row in some step
failed, was skipped at its re-screen, or did not verify, or a step's helper
answered UNKNOWN (a layout step on a runner build without page-targeted layout
included), 2 an unknown --skip step, a --tab name no tab carries, or a --port
that is not a port number, 3 UNKNOWN: the runner (or, under --tab, its tab names)
could not be read, so nothing was triaged, or the --act lock file could not be
opened, 4 BUSY: another --act pass holds this runner's lock (its pid, start
and pass id are printed; the holder writes them just after taking the lock,
so for a moment they can name the previous holder), so nothing was triaged.
"""
import argparse
import base64
import datetime as dt
import fnmatch
import http.client
import importlib.util
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid

sys.dont_write_bytecode = True
_here = os.path.dirname(os.path.abspath(__file__))
_spec = importlib.util.spec_from_file_location("nss", os.path.join(_here, "nudge-stopped-sessions.py"))
nss = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(nss)
cfs = nss.cfs

STEPS = ("close", "limit", "name", "layout", "nudge")
NAME_RAN = re.compile(r"<command-name>/name</command-name>")
# The line /name ends its reply with (its step 4): "/rename <prs> <words>".
RENAME_LINE = re.compile(r"^[ \t>`]*/rename[ \t]+(.+?)[ \t`]*$", re.M)
NAME_MAX = 80


# ---------------------------------------------------------------- typing
RESCREEN_NOW_SAYS = "re-screen now says "
RESCREEN_STOPPED = RESCREEN_NOW_SAYS + "STOPPED"


def ready_to_type(tid, idle_min, cooldown_h, own, want="STOPPED"):
    """Re-screen one row just before typing into it: nudge_one's pre-send
    checks in nudge-stopped-sessions.py, for a prompt other than /next-move.
    Returns (ok, msg, tx): ok only when the row still reads `want`, its output
    is still, and on the final screen no usage-limit menu is open and its input
    prompt is empty."""
    t = next((x for x in cfs.terminals() if x["id"] == tid), None)
    if t is None:
        return False, "terminal no longer listed", None
    ready, err = cfs.readiness()
    if err:
        return False, f"readiness unreadable at re-screen ({err[:80]})", None
    row = cfs.open_rows().get(tid)
    verdict, why = cfs.classify(t, row, cfs.proc_table(), idle_min, own, ready)
    tx = cfs.transcript_facts(row) if row else None
    # The same coord / PR signals the screen read, so the two never disagree on a /next-move hold.
    ext = nss.external_signals(tx, row) if verdict in nss.STOPPED_FROM else None
    verdict, why = nss.judge(verdict, why, nss.row_facts(row, ready), tx, time.time() * 1000, cooldown_h,
                             False, ext)
    if verdict != want:
        return False, f"{RESCREEN_NOW_SAYS}{verdict}: {'; '.join(why)}", tx
    moving = cfs.output_moving(tid)
    if moving is not False:
        return False, "terminal output still moving" if moving else "terminal output could not be sampled", tx
    # A prepare can start after the pass's own read. This read can take seconds,
    # so it comes before the prompt look below, which must stay the last thing here.
    prep, prep_text = cfs.prepare_status()
    if prep != "clear":
        return False, f"re-screen: {prep_text}", tx
    refused = nss.runner_refusal(tid)
    if refused:
        return False, f"re-screen: {refused}", tx
    # submit-prompt pastes onto whatever the input box holds, so a draft typed
    # during the re-screen must not ride along. The replay wraps at the pane's
    # width, as the screen's does, or a Windows idle prompt reads as a draft.
    raw = cfs.raw_tail(tid)
    # An open usage-limit menu takes the next Enter as a choice, and prompt_state
    # does not count text drawn dim (a suggestion is dim), so a menu whose option
    # label is dim reads as an empty prompt there: an open menu refuses the send
    # by itself, read from this same final look.
    if raw is not None and wait_armed(cfs.ANSI_RE.sub("", raw)):
        return False, ("Claude's auto-resume is armed on this pane just before the send (its limit-wait banner), so "
                       "nothing is typed into it"), tx
    if raw is not None and limit_menu_open(cfs.ANSI_RE.sub("", raw)):
        return False, "Claude's usage-limit menu is open just before the send, so nothing is typed into it", tx
    state, typed = cfs.prompt_state(raw, cols=cfs.wrap_cols(t)) if raw is not None else ("unknown", "screen unreadable")
    if state != "empty":
        return False, f"input prompt not empty just before the send ({state}: {str(typed)[:50]!r})", tx
    return True, "", tx


# {terminal id: "sent" | "refused"} for every prompt submit() POSTed since the
# name step cleared it, the last one per pane: the pass ledger's record of which
# rows that step typed into.
SUBMITTED = {}


def submit(tid, message):
    """POST one prompt into a pane through the runner's submit-prompt route.
    Returns (sent, error): `sent` is False only when the runner refused it;
    otherwise the caller's read-back decides."""
    try:
        req = urllib.request.Request(f"{cfs.API}/terminals/{tid}/submit-prompt", method="POST",
                                     data=json.dumps({"message": message}).encode(),
                                     headers={"Content-Type": "application/json"})
        body = json.loads(urllib.request.urlopen(req, timeout=60).read() or b"{}")
    except urllib.error.HTTPError as e:
        SUBMITTED[tid] = "refused"
        try:  # a refused POST's body can be cut short: that must not end the pass
            body_text = e.read()[:200]
        except Exception:  # noqa: BLE001 - IncompleteRead, timeout, reset: the refusal itself is the fact
            body_text = b""
        return False, f"submit-prompt answered {e.code}: {body_text!r}"
    except Exception:  # the runner may have typed it anyway: the read-back decides
        SUBMITTED[tid] = "sent"
        return True, ""
    SUBMITTED[tid] = "sent"
    # The body is advisory: the caller's transcript read-back is the verdict.
    data = body.get("data") if isinstance(body, dict) else None  # envelope-ok: advisory; the read-back decides
    data = data if isinstance(data, dict) else {}
    if data.get("sanitized"):
        return True, "submit-prompt reports the message was altered on the way to the PTY; not verified"
    return True, ""


# ---------------------------------------------------------------- aftercare
# Claude Code's usage-limit menu, painted when a prompt reaches an exhausted
# account, or when a background subagent hits the limit. Triage chooses ONE
# option on it, "Wait here, then continue automatically ...", which arms
# Claude's own auto-resume at the reset (operator directive 2026-11-14: "part
# of the overlord functionality is to press option 2 on sessions that have run
# out of tokens"). It is chosen by its TEXT, never by its number: what a number
# selects depends on the account (with usage credits enabled, 2 is "Switch to
# usage credits", which is paid usage and opens a login dialog; a
# credits-required account draws "Add funds to continue with usage credits"),
# so wait_option_digit reads the digit off the one row carrying the wait text
# on the live screen, re-read just before the key. A narrow pane draws only the
# first option, and a screen with no single such row gets Esc instead
# (choose_wait's "fallback"). The bare digit selects, with no Enter: one
# measurement, 2026-11-14, Linux pane 6cbe5e90, recorded in the plan below; a
# Windows (ConPTY) pane is unmeasured. Esc on an ARMED wait cancels it ("Automatic continue
# cancelled"), so after the digit nothing else is typed into that pane in this
# run. The hand-off is still the runner's: it reads the limit message Claude
# prints (choosing the wait option prints it too, as Esc does), resumes the
# session in a new pane under another account, and closes this one. So the
# wait option goes first only when no account has headroom (account_headroom);
# otherwise the menu gets Esc and the hand-off wait, and the wait option only
# when the hand-off did not happen (plan
# 2026-11-14-the-overlord-chooses-wait-here-on-an-open-usage-limit-menu-by-its-text).
# The menu is matched by the screen verdict's own helpers, so the classifier
# that reads such a pane LIMITED and the steps that dismiss its menu read one
# screen alike (plan
# 2026-11-12-a-limit-hit-by-a-background-subagent-shows-only-the-rate-limit-menu-so-the-pane-is-never-migrated, D2).
LIMIT_MENU, LIMIT_MENU_STOP, MENU_OPEN, limit_menu_open = (cfs.LIMIT_MENU, cfs.LIMIT_MENU_STOP, cfs.MENU_OPEN,
                                                           cfs.limit_menu_open)
UNKNOWN_NEXT_MOVE = "Unknown command: /next-move"
SURVEY = "How is Claude doing this session?"
# Typed into a session whose own command set has no /next-move.
NEXT_MOVE_FROM_MAIN = ("This session has no /next-move command. Run it from qontinui-claude-config origin/main: "
                       "read .claude/commands/next-move.md at origin/main of the qontinui-claude-config repo "
                       "and follow it as if /next-move had been invoked.")


def screen_text(tid, chars=3000):
    """The ANSI-stripped end of a pane's screen: its last `chars` characters, or
    all that raw_tail reads when `chars` is None (what limit_menu_open takes,
    since it windows the text itself). None when unreadable."""
    raw = cfs.raw_tail(tid)
    if raw is None:
        return None
    text = cfs.ANSI_RE.sub("", raw)
    return text if chars is None else text[-chars:]


# {terminal id: keystroke writes attempted}, counted BEFORE each POST, so a write
# that raised still counts: it may have reached the pane. aftercare ends a pane
# whose look raised after it typed (Esc on a limit menu, 0 on a survey), rather
# than look again and type a second time into a session this run does not own.
KEYS_WRITTEN = {}


def write_keys(tid, keys):
    """Write raw keystrokes into a pane, counted in KEYS_WRITTEN first."""
    KEYS_WRITTEN[tid] = KEYS_WRITTEN.get(tid, 0) + 1
    post_keys(tid, keys)


def post_keys(tid, keys):
    """The runner's POST /terminals/{id}/write, the keys base64-encoded."""
    req = urllib.request.Request(f"{cfs.API}/terminals/{tid}/write", method="POST",
                                 data=json.dumps({"data": base64.b64encode(keys).decode()}).encode(),
                                 headers={"Content-Type": "application/json"})
    urllib.request.urlopen(req, timeout=20).read()


# The menu's wait row, its words with any whitespace or none between them (the
# renderer drops spaces: "2. Waithere,thencontinueautomaticallyatNov15,4pm").
# Its digit is the row's own; group 1.
WAIT_OPTION = re.compile(r"(?<![0-9])([1-9])\.\s*Wait\s*here,?\s*then\s*continue\s*automatically", re.I)
# Claude Code's limit-wait banner once the wait option is armed (2.1.304 bundle,
# its auto-resume copy object: waiting:"Continuing automatically {when} \xB7 esc
# to cancel", started:"Usage limit reached \xB7 continuing automatically {when}
# \xB7 esc to cancel"; never yet observed on a pane, since the one measured pane's
# banner was covered by a dialog, so a row it misses reads SENT?). The menu's own row reads
# "continue automatically", never "continuing", so the row cannot match it. A
# goal-mode session draws its own: waiting:"Goal paused \xB7 usage limit reached
# \xB7 continues automatically when it resets" (no esc hint), the second arm.
WAIT_BANNER = re.compile(r"continuing\s*automatically.{0,200}?esc\s*to\s*cancel"
                         r"|usage\s*limit\s*reached\s*\W{0,3}\s*continues\s*automatically", re.I | re.S)
# The open menu's row when Claude's auto-resume is ALREADY armed (2.1.304 bundle:
# {label:"Don't continue automatically", value:"cancel-auto-resume"} replaces the
# wait row). Such a menu gets nothing: its wait row is gone, and an Esc or that
# row would cancel the wait.
ARMED_OPTION = re.compile(r"Don.?t\s*continue\s*automatically", re.I)
# Claude Code's notice that an armed wait was cancelled; a banner before it no longer holds.
WAIT_CANCELLED = re.compile(r"Automatic\s*continue\s*cancelled", re.I)
# Turn output after a banner: an assistant or tool bullet (U+23FA), or a running turn.
STALE_AFTER_BANNER = re.compile("\u23fa|esc\\s*to\\s*interrupt", re.I)
# The runner's own exhaustion line for an account (isAccountExhausted in the
# runner's src/components/settings/types.ts, probe_result_exhausted in
# src-tauri/src/commands/ai_settings.rs; mirrored by spawn-independent-claude.py
# _account_is_exhausted). Kept equal to those, so "headroom" here means "the
# runner's hand-off has an account to move to".
EXHAUSTION_UTILIZATION = 0.99
# The HTTP status a runner probe error names when the usage API answered
# ("API error (429): ..."); an error without one never reached the API.
PROBE_HTTP_STATUS = re.compile(r"\(\s*[1-5]\d\d\s*\)")


def wait_option_digit(text):
    """The digit of the open usage-limit menu's "Wait here, then continue
    automatically" row in `text` (the ANSI-stripped tail, as limit_menu_open
    takes it), or None: no open menu, no such row (a narrow pane draws only
    option 1), more than one, or a digit that labels more than one row in the
    menu. Only the menu itself is read, from its first option to its key hint,
    so a row left in scrollback never counts. Pure."""
    menu = open_menu_text(text)
    if not menu:
        return None
    rows = WAIT_OPTION.findall(menu)
    if len(rows) != 1:
        return None
    digit = rows[0]
    if len(re.findall(rf"(?<![0-9]){digit}\.", menu)) != 1:
        return None
    return digit


def account_exhausted(entry):
    """The runner's exhaustion predicate over one GET /analytics/account-usage
    row (see EXHAUSTION_UTILIZATION): it will not serve a request right now.
    Pure."""
    if entry.get("error") is not None:
        return True
    if (entry.get("utilization") or 0) >= EXHAUSTION_UTILIZATION:
        return True
    session = entry.get("session_utilization")
    if session is not None and session >= EXHAUSTION_UTILIZATION:
        return True
    status = (entry.get("status") or "").lower()
    return any(w in status for w in ("reject", "block", "exceed"))


def account_headroom():
    """True when some account in the runner's GET /analytics/account-usage is
    not exhausted (account_exhausted), so the runner's hand-off has an account
    to move a session to; False when the read answered with accounts and every
    one is exhausted; None (UNKNOWN) when the read failed, its "data" was
    absent or not a list, it listed no account, or no account has headroom
    while some account was UNMEASURED: its probe error carries no HTTP status
    (the runner never reached the usage API for it). A probe error WITH a
    status, such as an exhausted account's "API error (429)", is a measurement,
    and counts as exhausted exactly as in the runner's predicate. None takes the
    Esc-and-hand-off path, as True does: the wait option then follows only a
    hand-off that did not happen. Read through cfs.read, so --port is honoured
    and an absent key is an error, not an empty fleet. The route PROBES every
    configured account (and refreshes the runner's selection snapshot), so it
    is called once per limit step, never per pane."""
    try:
        rows = cfs.read("/analytics/account-usage", "data", 30)
        if not isinstance(rows, list) or not rows or not all(isinstance(r, dict) for r in rows):
            return None
        if not all(account_exhausted(r) for r in rows):
            return True
        unmeasured = [r for r in rows if r.get("error") is not None and not PROBE_HTTP_STATUS.search(str(r["error"]))]
        return None if unmeasured else False
    except Exception:  # http.client's too, and a row the predicate cannot read: UNKNOWN
        return None


def open_menu_text(text):
    """The open usage-limit menu in `text` (the ANSI-stripped tail), from its
    first option to its key hint, with each run of spaces read as one; "" when
    no menu is open. Pure."""
    if not limit_menu_open(text):
        return ""
    window = cfs.HSPACE_RUN.sub(" ", text)[-cfs.MENU_WINDOW:]
    m = cfs.MENU_OPEN.search(window)
    return window[m.start():m.end()] if m else ""


def wait_armed(text):
    """True when `text` (the ANSI-stripped tail) shows Claude's auto-resume
    already armed: an open menu whose wait row became "Don't continue
    automatically", or, with no menu open, the limit-wait banner in the screen's
    last MENU_WINDOW characters (each run of spaces read as one, so a pane padded
    to full width reads the same) with no cancel notice after it. Such a pane is waiting
    for its reset by itself, and nothing is typed into it: an Esc cancels the
    wait. Pure."""
    menu = open_menu_text(text)
    if menu:
        return bool(ARMED_OPTION.search(menu))
    tail = cfs.HSPACE_RUN.sub(" ", text or "")[-cfs.MENU_WINDOW:]
    banners = list(WAIT_BANNER.finditer(tail))
    if not banners:
        return False
    after = tail[banners[-1].end():]
    # A banner left in scrollback by an earlier wait is followed by what came
    # after it: the cancel notice, the resumed turn's output or its spinner, or
    # the next limit message. Any of those means it no longer holds.
    return not (WAIT_CANCELLED.search(after) or STALE_AFTER_BANNER.search(after) or cfs.LIMIT_RE.search(after))


def choose_wait(tid, where=None, settle_s=8):
    """Choose the open usage-limit menu's "Wait here, then continue
    automatically" option, by its text. Returns (state, message):
    "closed"   the menu is no longer open; nothing typed.
    "unread"   the screen could not be read; nothing typed.
    "held"     a restart prepare is in force, or the runner's list keeps
               the tab; nothing typed.
    "armed"    the menu shows Claude's auto-resume already armed ("Don't
               continue automatically"); nothing typed, and nothing may be.
    "fallback" no single wait row on the screen read just before the key;
               nothing typed, and the caller sends its Esc instead.
    "waiting"  the digit went in, the menu closed, and Claude's limit-wait
               banner shows after it.
    "sent"     the digit went in and the menu closed, but no banner could be
               read (a dialog queued behind the menu can take the screen:
               measured 2026-11-14, a subagent's permission prompt).
    "failed"   the digit went in and the menu is still open.
    The prepare read and the runner's list come first, so the screen read is the
    last read before the key (ready_to_type's rule). One key at most, never a second: a second
    digit lands in whatever dialog the menu uncovered. `where`, when given, has
    its "step" set to name the key just before it is sent."""
    prep, prep_text = cfs.prepare_status()
    refused = nss.runner_refusal(tid) if prep == "clear" else None
    text = screen_text(tid, chars=None)
    if text is None:
        return "unread", "its screen could not be read, so nothing was typed"
    if not limit_menu_open(text):
        return "closed", "its usage-limit menu is no longer open"
    if prep != "clear":
        return "held", f"its usage-limit menu was left open because a restart prepare is in force ({prep_text})"
    if refused:
        return "held", f"its usage-limit menu was left open: {refused}"
    if wait_armed(text):
        return "armed", ("its menu shows Claude's auto-resume already armed ('Don't continue automatically'); "
                         "nothing typed, since an Esc would cancel it")
    digit = wait_option_digit(text)
    if digit is None:
        return "fallback", ("no single 'Wait here, then continue automatically' row on its menu (a narrow pane draws "
                            "only option 1)")
    if where is not None:
        where["step"] = f"the {digit} that chooses the wait option on its usage-limit menu"
    write_keys(tid, digit.encode())
    chose = f"chose option {digit}, 'Wait here, then continue automatically', by its text"
    deadline, after = time.time() + settle_s, None
    while True:
        time.sleep(2)
        try:
            after = screen_text(tid, chars=None)
        except Exception:  # http.client's too: the key went in, so the verdict is unverified, never a retry
            after = None
        if after is not None and not limit_menu_open(after):
            # Anchored on the menu's own wait row in the whole screen: a banner
            # before the key is never this key's. No row found, no anchor: SENT?.
            flat = cfs.HSPACE_RUN.sub(" ", after)
            rows = [m.end() for m in WAIT_OPTION.finditer(flat)]
            if rows and WAIT_BANNER.search(flat, rows[-1]):
                return "waiting", f"{chose}; Claude shows its limit-wait banner"
        if time.time() >= deadline:
            break
    if after is None:
        return "sent", f"{chose}; the screen could not be read back"
    if limit_menu_open(after):
        return "failed", f"{chose}; the menu is still open, and nothing more is typed"
    return "sent", f"{chose}; the menu closed, but no limit-wait banner is on screen"


def session_id(rows, tid):
    """The Claude session id a registry read (cfs.open_rows()) records for a
    pane, or "". The caller reads the registry once for all its panes: a
    registry read is slow on a loaded runner."""
    return (rows.get(tid) or {}).get("claudeSessionId") or ""


def successor(sid, gone, wait_s=30):
    """The pane, other than `gone`, that now holds Claude session `sid`, or ""."""
    deadline = time.time() + wait_s
    while sid:
        found = [i for i, r in cfs.open_rows().items() if i != gone and (r or {}).get("claudeSessionId") == sid]
        if found or time.time() >= deadline:
            return found[0] if found else ""
        time.sleep(2)
    return ""


def wait_for_handoffs(panes, wait_s=30, found=None):
    """Wait, against ONE deadline, for the runner to move the sessions of every
    pane in `panes` ({terminal id: Claude session id or None}). Fills and returns
    `found`, {terminal id: (state, message)} for each pane that closed: "handed"
    (another pane holds the same Claude session) or "gone" (no other pane does, or
    the session id is unknown, so none could be looked for). A pane absent from it
    is still listed after the wait. `found` is passed in so a raise partway (the
    /terminals read, successor's own read) leaves the panes already settled."""
    found = {} if found is None else found
    left = dict(panes)
    deadline = time.time() + wait_s
    while left and time.time() < deadline:
        time.sleep(2)
        listed = {t["id"] for t in cfs.terminals()}
        for tid, sid in list(left.items()):
            if tid in listed:
                continue
            del left[tid]
            new = successor(sid, tid)
            if new:
                found[tid] = "handed", f"the runner resumed the session in pane {new[:8]} under another account"
            else:
                found[tid] = "gone", ("the pane closed, but no other pane holds its session" if sid else
                                      "the pane closed; its session id is unknown, so no other pane could be checked for it")
    return found


def dismiss_open_menu(tid, where=None):
    """The step after a wait the runner did not answer: if the pane's usage-limit
    menu is still open, choose its "Wait here, then continue automatically"
    option (choose_wait), and dismiss it with Esc only when no such row can be
    read. Returns (state, message): "waiting" or "sent" when the wait option
    went in (verified, or not), "chose" when it went in and the menu stayed
    open, else "listed". After "waiting", "sent" or "chose" nothing more may be
    typed into the pane: an Esc would cancel the armed wait. The same rule as
    hand_off_limited and ready_to_type: the prepare read comes first, so the
    menu look is the last read before the key, and under a prepare the pane is
    left alone. `where`, when given, is a dict whose "step" is set to name the
    key just before it is sent, so a caller that catches a raise names the call
    that raised."""
    state, why = choose_wait(tid, where)
    if state == "closed":
        return "listed", "the runner did not move the session"
    if state == "unread":
        return "listed", f"the runner did not move the session; {why}"
    if state == "held":
        return "listed", f"the runner did not move the session; {why}"
    if state in ("waiting", "sent", "armed"):
        return ("waiting" if state == "armed" else state), f"the runner did not move the session; {why}"
    if state == "failed":
        return "chose", f"the runner did not move the session; {why}"
    if where is not None:
        where["step"] = "the second Esc on its usage-limit menu"
    write_keys(tid, b"\x1b")
    return "listed", f"the runner did not move the session; its usage-limit menu was dismissed with Esc: {why}"


def await_handoff(tid, sid, wait_s=30, where=None):
    """Wait for the runner to move a session that hit a usage limit. Returns
    (state, message). "handed": another pane holds the same Claude session.
    "gone": the pane closed and no other pane holds its session, or its session
    id is unknown, so none could be looked for. Otherwise the pane is still
    listed after the wait, and dismiss_open_menu's state is returned: "waiting",
    "sent" or "chose" when the menu's wait option went in, "listed" when it did
    not (the menu was closed, held, or dismissed with Esc). A pane
    that closes near the end of the wait also waits on successor's own read, so
    the whole wait can reach about twice `wait_s`. `where`: see
    dismiss_open_menu. The wait is wait_for_handoffs's, which hand_off_limited
    runs once for every pane it sent an Esc to."""
    got = wait_for_handoffs({tid: sid}, wait_s)
    return got[tid] if tid in got else dismiss_open_menu(tid, where)


# {terminal id: {"limit_step", "why"}} for each limit-step row that ended on the
# menu's wait option, so the pass ledger can tell a WAITING row from a HANDED one
# (both are "done"); PASS.handed_off attaches it as the row's detail.
LIMIT_DETAIL = {}


def hand_off_limited(targets, a, own, outcomes=None):
    """Type /next-move into each LIMITED session. The prompt reaches the
    exhausted account, Claude prints its limit message, and the runner moves
    the session to another account; aftercare reads that back, and redirects a
    session with no /next-move, whose redirect is then the prompt that reaches
    the account. A pane whose usage-limit menu is open gets Esc first, which
    can deliver the limit by itself. Every such Esc is sent before any wait, and
    the runner's move is then waited for on all of those panes against one
    shared deadline (wait_for_handoffs). A moved pane reads HANDED, and one that
    closed with its session nowhere reads GONE, both with nothing typed. A
    pane the runner did not move, whose menu is still open, gets the menu's
    wait option and ends there (WAITING / SENT? / FAILED), or the second Esc
    when no wait row can be read (dismiss_open_menu); with no account headroom
    pass 1 chooses the wait option at once. Then the re-screen: when that reads the row STOPPED
    after the Esc (its reset passed and the Esc unstuck it), the row is skipped,
    not failed, and nothing is typed (the nudge step works from the pre-act
    screen, where it read LIMITED, so a later pass picks it up); any
    other re-screen refusal after an Esc is a failure. A runner call that
    raises, from the look for the menu to the /next-move POST, ends that row
    and the step goes on to the next: FAILED once anything went out to the pane
    (naming the call that raised), else SKIPPED. Returns the count that did not
    complete. `outcomes`, when given, receives each row's pass-ledger outcome
    by terminal id. After an Esc a row is never skipped (a row never typed
    into): one that ends in this step is done when HANDED, skipped when unstuck, unknown
    when GONE with no session id, and failed otherwise; one sent /next-move is
    settled by aftercare."""
    failures, sent = 0, []
    outcomes = {} if outcomes is None else outcomes
    state_of = {}  # terminal id -> (touched, where): what went out to the pane, and the call in flight
    esc_sent = {}  # terminal id -> session id, for each pane an Esc went out to

    def raised(r, touched, where, e):
        """http.client's too: nothing more is typed, and the step goes on. An Esc or a
        POST can reach the pane even when its reply is torn, so a pane anything went out
        to is FAILED and never looked at or typed into again (as aftercare does); one
        nothing went out to is SKIPPED, as the name step's re-screen reads a raise."""
        nonlocal failures
        tid = r["terminalId"]
        failures += 1
        outcomes[tid] = "failed" if touched else "skipped"
        print(f"  {'FAILED ' if touched else 'SKIPPED'} {tid[:8]}  {r['name'][:50]} - {where['step']} raised "
              f"({type(e).__name__}: {str(e)[:80]}); not typed into{' again' if touched else ''}: read the pane "
              "with --report")
    # Pass 1: every Esc goes out before any wait. A menu left open holds the prompt. The
    # prepare read comes first, so the menu look is the last read before the Esc
    # (ready_to_type's rule); under a prepare the pane is left alone, and ready_to_type
    # refuses the row in pass 3. When a background subagent hit the limit, the menu is all
    # the pane shows, and this Esc alone can let the main session print the limit message
    # the runner moves the session on (plan
    # 2026-11-12-a-limit-hit-by-a-background-subagent-shows-only-the-rate-limit-menu-so-the-pane-is-never-migrated).
    #
    # When no account has headroom (account_headroom() is False) there is nowhere to
    # hand the session to, so the open menu gets its "Wait here, then continue
    # automatically" option instead (choose_wait) and the row ends here: WAITING, SENT?
    # or FAILED, never typed into again. A menu with no such row gets the Esc as before.
    skipped = set()  # rows pass 1 already ended (a raise, or the wait option chosen)
    # Read once, at the first open menu, and only then: the route probes every account.
    # The pane is looked at AGAIN after it, so its look stays the last read before its
    # key (ready_to_type's rule). account_headroom never raises.
    headroom = []

    def end_wait_row(r, state, why):
        """End a row the wait option went into: never typed into again. An Esc
        cancels an armed wait; what a typed prompt does to one is unmeasured (the
        bundle reads it as a takeover that re-arms), so nothing is typed either."""
        nonlocal failures
        tid = r["terminalId"]
        label, outcome = {"waiting": ("WAITING", "done"), "sent": ("SENT?  ", "sent_unconfirmed")}.get(
            state, ("FAILED ", "failed"))
        failures += state != "waiting"
        outcomes[tid] = outcome
        LIMIT_DETAIL[tid] = {"limit_step": label.strip().lower(), "why": why[:300]}
        print(f"  {label} {tid[:8]}  {r['name'][:50]} - {why}")

    for r in targets:
        tid, sid = r["terminalId"], r.get("claudeSessionId")
        touched, where = False, {"step": "the look for an open usage-limit menu"}
        state_of[tid] = [touched, where]
        typed = KEYS_WRITTEN.get(tid, 0)
        try:
            clear = cfs.prepare_status()[0] == "clear"
            text = screen_text(tid, chars=None) or ""
            if clear and limit_menu_open(text) and not wait_armed(text):
                if not headroom:
                    where["step"] = "the account-usage read"
                    headroom.append(account_headroom())
                # The probe took time, and so does the runner's list: a tab that list
                # keeps a prompt out of gets no key, and ready_to_type refuses its row
                # in pass 3. Then the look again, as the last read before this pane's key.
                where["step"] = "the runner's list of finished sessions"
                clear = cfs.prepare_status()[0] == "clear" and not nss.runner_refusal(tid)
                where["step"] = "the look for an open usage-limit menu"
                text = screen_text(tid, chars=None) or ""
            if wait_armed(text):  # Claude waits for the reset by itself; an Esc would cancel that
                end_wait_row(r, "waiting", "Claude's auto-resume is already armed on this pane (its limit-wait "
                                           "banner, or a menu offering 'Don't continue automatically'); nothing typed")
                skipped.add(tid)
                continue
            if clear and limit_menu_open(text):
                if headroom[0] is False:
                    where["step"] = "the look for its menu's wait option"
                    state, why = choose_wait(tid, where)
                    if state in ("waiting", "sent", "failed", "armed"):
                        state_of[tid][0] = state != "armed"
                        end_wait_row(r, "waiting" if state == "armed" else state,
                                   "no account has headroom, so nothing can take the session over; " + why)
                        skipped.add(tid)
                        continue
                    if state != "fallback":  # closed, unread or held since the look: pass 3 re-screens it
                        continue
                state_of[tid][0], where["step"] = True, "the Esc on its usage-limit menu"
                esc_sent[tid] = sid
                write_keys(tid, b"\x1b")
        except Exception as e:
            raised(r, state_of[tid][0] or KEYS_WRITTEN.get(tid, 0) > typed, where, e)
            skipped.add(tid)
    # Pass 2: one wait for the runner's move, for every pane an Esc went out to.
    found, wait_err = {}, None
    live = {t: sid for t, sid in esc_sent.items() if t not in skipped}
    if live:
        try:
            wait_for_handoffs(live, found=found)
        except Exception as e:  # the panes it settled before the raise keep their answer
            wait_err = e
    # Pass 3: each row in its own order.
    for r in targets:
        tid, sid = r["terminalId"], r.get("claudeSessionId")
        if tid in skipped:
            continue
        touched, where = state_of[tid]
        reached = False
        try:
            if tid in esc_sent:
                where["step"] = "the hand-off read after its Esc"
                if tid not in found and wait_err is not None:
                    raise wait_err
                if tid in found:
                    state, why = found[tid]
                else:
                    state, why = dismiss_open_menu(tid, where)
                if state == "handed":
                    outcomes[tid] = "done"
                    print(f"  HANDED  {tid[:8]}  {r['name'][:50]} - {why}")
                    continue
                if state == "gone":  # aftercare's GONE: the pane is not re-screened
                    failures += 1
                    outcomes[tid] = "failed" if sid else "unknown"
                    print(f"  GONE    {tid[:8]}  {r['name'][:50]} - {why}")
                    continue
                if state in ("waiting", "sent", "chose"):  # the wait option went in: never typed into again
                    end_wait_row(r, "failed" if state == "chose" else state, why)
                    continue
            where["step"] = "the re-screen"
            ok, msg, _ = ready_to_type(tid, a.idle_min, a.cooldown_hours, own, want="LIMITED")
            reached = ok
            if ok:
                # The POST goes out from here, so a raise from submit (its read of a
                # refused POST's reply included) ends the row FAILED as well.
                touched, where["step"] = True, "the /next-move POST"
                ok, msg = submit(tid, "/next-move")
        except Exception as e:
            raised(r, touched, where, e)
            continue
        if not ok:
            # The Esc unstuck the row: its reset passed, so the re-screen reads STOPPED
            # now, where it read LIMITED at screen time. Nothing is wrong and nothing is
            # typed; the nudge step owns a STOPPED row.
            # Nothing nudges it this pass (the nudge step works from the pre-act screen,
            # where it read LIMITED), so it is skipped, not done: a later pass picks it up.
            if tid in esc_sent and not reached and msg.startswith(RESCREEN_STOPPED):
                outcomes[tid] = "skipped"
                print(f"  SKIPPED {tid[:8]}  {r['name'][:50]} - the Esc on its menu let it resume (unstuck); not typed "
                      f"this pass, a later pass picks it up: {msg}")
                continue
            failures += 1
            # reached: the runner refused the POST; touched: an Esc went in before it
            outcomes[tid] = "failed" if reached or touched else "skipped"
            print(f"  SKIPPED {tid[:8]}  {r['name'][:50]} - {msg}")
            continue
        outcomes[tid] = "sent_unconfirmed"  # until aftercare reads the handoff back
        print(f"  SENT    {tid[:8]}  {r['name'][:50]} - /next-move")
        sent.append(tid)
    # Each pane's session as the screen read it, before any handoff moved it.
    return failures + aftercare(sent, a, own, wait_s=90, limited=True, outcomes=outcomes,
                                sids={r["terminalId"]: r.get("claudeSessionId") for r in targets})


def answered_unknown(text):
    """True when the pane answered its last /next-move with "Unknown command".
    The reply is searched for after the last /next-move echo, not in a fixed
    window at the screen's end: the input box and status lines Claude Code
    redraws below the reply can run past any such window on a wide pane, and a
    reply left from an earlier /next-move must not read as this one's. Pure.
    Plan 2026-11-07-triage-sessions-ten-gaps-from-an-every-page-act-run, Phase 5."""
    reply = text.rfind(UNKNOWN_NEXT_MOVE)
    if reply < 0:
        return False
    echo = text.replace(UNKNOWN_NEXT_MOVE, "\0" * len(UNKNOWN_NEXT_MOVE)).rfind("/next-move")
    return echo < reply


def running_now(text):
    """cfs.running_turn, over the text after the last Unknown command reply when
    there is one: that reply ends no turn, so a spinner older than it is not a
    turn running now. Pure."""
    reply = text.rfind(UNKNOWN_NEXT_MOVE)
    return cfs.running_turn(text if reply < 0 else text[reply + len(UNKNOWN_NEXT_MOVE):])


def last_screen_state(text):
    """A short description of a pane's last screen, for a PENDING row. Pure."""
    if text is None:
        return "no screen read"
    lines = [ln.strip() for ln in text.splitlines() if set(ln.strip()) - set("\u2500\u2501 ")]
    # ascii(): the row prints to whatever console runs this, cp1252 included.
    return f"last screen line {ascii(lines[-1][:80])}" if lines else "screen blank"


def aftercare(tids, a, own, wait_s=60, limited=False, outcomes=None, sids=None, watch=None):
    """Watch panes this run just typed into, and print one row for each. A pane
    that closes with its session in a new pane was moved by the runner to
    another account (HANDED); one that closes with its session nowhere is GONE,
    whether a sweep finds it gone or it closes while its limit menu's hand-off
    is awaited; one whose limit menu stays open was not moved, and the menu's
    "Wait here, then continue automatically" option is chosen by its text
    (WAITING, or SENT? when unverified), or, with no such row, the menu is
    dismissed with Esc (FAILED). An "Unknown command: /next-move" reply gets the command
    from origin/main (REDIRECT). A redirected pane stays watched, since the
    redirect is a prompt too and can open the limit menu. A pane drops out once
    its turn is visibly running (WORKING; under `limited` the panes were
    LIMITED, so that also means the account has capacity again), it closes, or
    it was handled.

    `sids` maps a pane to the Claude session the caller's screen read for it (a
    screen row's claudeSessionId), so a pane the runner moves after its send is
    still followed to its new pane. One registry read fills any pane `sids`
    lacks. The deadline starts after that read, and a sweep that starts always
    finishes, so every pane is looked at at least once however slow the reads
    are. A pane still pending at the deadline gets a PENDING row. A look that
    raises is retried at the next sweep, unless it had already typed into the
    pane (KEYS_WRITTEN): that pane ends FAILED, so nothing is typed into it twice.

    Returns the count of panes whose handling did not complete, PENDING ones
    included. `outcomes`, when given, receives the pass-ledger outcome of each
    pane; a PENDING pane stays sent_unconfirmed. `watch`, when given, receives
    each pane's watch rows as {"verdict", "message"[, "redirected"]}: the nudge
    step merges them into its helper's own --rows-out row (merge_watch), never
    into the outcome."""
    outcomes = {} if outcomes is None else outcomes
    watch = {} if watch is None else watch
    pending = dict.fromkeys(tids)  # ordered: the rows come out in the order the panes were sent
    given = sids or {}
    sids = {tid: given.get(tid) or "" for tid in pending}
    if not all(sids.values()):
        try:
            rows = cfs.open_rows()
        except Exception:  # http.client's too: such a pane is still watched by its screen
            rows = {}
        sids.update({tid: session_id(rows, tid) for tid, sid in sids.items() if not sid})
    redirected, failures, swept, errors, last = set(), 0, False, {}, {}
    start = time.time()

    def seen(tid, verdict, msg):  # the watch row this pane ended on, for merge_watch
        watch[tid] = dict({"verdict": verdict, "message": msg[:300]}, **({"redirected": True} if tid in redirected
                                                                          else {}))
    deadline = start + wait_s
    while pending and (not swept or time.time() < deadline):
        swept = True
        time.sleep(5)
        try:
            listed = {t["id"]: t for t in cfs.terminals()}
        except Exception:  # http.client's too: this sweep reads the screens only
            listed = None
        for tid in list(pending):
            # A look whose read raises keeps the pane for the next sweep, and its
            # PENDING row names the failure; one pane never ends the others' watch.
            # A look that raised AFTER it typed into the pane ends it FAILED instead:
            # looking again could type into it a second time.
            errors.pop(tid, None)
            typed = KEYS_WRITTEN.get(tid, 0)
            try:
                if listed is not None and tid not in listed:
                    new = successor(sids[tid], tid)
                    failures += not new
                    outcomes[tid] = "done" if new else "failed" if sids[tid] else "unknown"
                    if new:
                        msg = f"the runner resumed the session in pane {new[:8]} under another account"
                    elif sids[tid]:
                        msg = "the pane closed, and no other pane holds its session"
                    else:
                        msg = "the pane closed; its session id is unknown, so no other pane could be checked for it"
                    print(f"  {'HANDED ' if new else 'GONE   '} {tid[:8]}  - {msg}")
                    seen(tid, "HANDED" if new else "GONE", msg)
                    del pending[tid]
                    continue
                full = screen_text(tid, chars=None)
                if full is None:
                    continue
                text = full[-3000:]
                last[tid] = text
                if limit_menu_open(full):
                    state, msg = await_handoff(tid, sids[tid])
                    if state == "gone":  # closed during the wait: the same GONE reading as above
                        failures += 1
                        outcomes[tid] = "failed" if sids[tid] else "unknown"
                        print(f"  GONE    {tid[:8]}  - {msg}")
                        seen(tid, "GONE", msg)
                        del pending[tid]
                        continue
                    # HANDED: moved. WAITING: the menu's wait option went in and Claude shows
                    # its limit-wait banner, so it resumes at the reset by itself. SENT?: the
                    # option went in, unverified. FAILED: anything else. None is typed again.
                    label = {"handed": "HANDED", "waiting": "WAITING", "sent": "SENT?"}.get(state, "FAILED")
                    failures += label not in ("HANDED", "WAITING")
                    outcomes[tid] = {"HANDED": "done", "WAITING": "done", "SENT?": "sent_unconfirmed"}.get(label,
                                                                                                         "failed")
                    if limited and state in ("waiting", "sent", "chose"):  # the wait option went in
                        LIMIT_DETAIL[tid] = {"limit_step": label.lower(), "why": msg[:300]}
                    print(f"  {label:<7} {tid[:8]}  - {msg}")
                    seen(tid, label, msg)
                    del pending[tid]
                elif tid not in redirected and answered_unknown(text):
                    if listed is None:
                        # The redirect's prompt check replays the pane at its width,
                        # which only its /terminals row gives: the next sweep retries.
                        errors[tid] = "the /terminals read failed, so the redirect's prompt check could not run"
                        continue
                    ok, msg = ready_for_redirect(tid, listed[tid])
                    if ok:
                        _, err = submit(tid, NEXT_MOVE_FROM_MAIN)
                        ok, msg = not err, err
                    failures += not ok
                    print(f"  {'REDIRECT' if ok else 'FAILED  '} {tid[:8]}  - "
                          + ("no /next-move here; asked it to run the one on qontinui-claude-config origin/main"
                             if ok else f"no /next-move here, and the redirect was not sent: {msg}"))
                    if ok:
                        redirected.add(tid)
                        deadline = max(deadline, time.time() + 30)
                    else:
                        outcomes[tid] = "failed"
                        seen(tid, "FAILED", f"no /next-move here, and the redirect was not sent: {msg}")
                        del pending[tid]
                elif running_now(text):
                    outcomes[tid] = "done"  # the prompt reached a session that is now working
                    msg = "the prompt started a turn" + (": this account has capacity again" if limited else "")
                    print(f"  WORKING {tid[:8]}  - {msg}")
                    seen(tid, "WORKING", msg)
                    del pending[tid]
            except Exception as e:  # http.client's too
                err = f"{type(e).__name__}: {str(e)[:80]}"
                if KEYS_WRITTEN.get(tid, 0) > typed:
                    failures += 1
                    outcomes[tid] = "failed"
                    msg = (f"a look raised after it typed into the pane ({err}); not looked at again, so nothing "
                           "is typed twice: read the pane with --report")
                    print(f"  FAILED  {tid[:8]}  - {msg}")
                    seen(tid, "FAILED", msg)
                    del pending[tid]
                else:
                    errors[tid] = err
    waited = round(time.time() - start)
    for tid in pending:
        failures += 1
        outcomes.setdefault(tid, "sent_unconfirmed")
        saw = ("redirected, then no HANDED, FAILED or WORKING" if tid in redirected
               else "no HANDED, REDIRECT, FAILED or WORKING")
        why = f" (its last look failed: {errors[tid]})" if tid in errors else ""
        msg = (f"{saw} reading within {waited} s{why}; {last_screen_state(last.get(tid))}; read the pane again "
               "with --report")
        print(f"  PENDING {tid[:8]}  - {msg}")
        seen(tid, "PENDING", msg)
    return failures


def ready_for_redirect(tid, term):
    """(ok, why) for typing the redirect. The full re-screen cannot be used:
    "Unknown command" ends no turn, so the spinner line above it still reads as
    a running turn. Instead the reply must be the last thing on screen, the
    output still, and the prompt empty. Claude's optional session survey can
    print after the reply; it is dismissed with 0 first. A prepare that started
    since the prompt this follows stops it before any key reaches the pane.
    `term` is the pane's /terminals row: the prompt is replayed at its width."""
    prep, prep_text = cfs.prepare_status()
    if prep != "clear":
        return False, prep_text
    text = screen_text(tid) or ""
    if SURVEY in text[text.rfind(UNKNOWN_NEXT_MOVE):]:
        write_keys(tid, b"0")
        time.sleep(2)
        text = screen_text(tid) or ""
        if SURVEY in text[text.rfind(UNKNOWN_NEXT_MOVE):]:
            return False, "the session survey after the Unknown command reply did not dismiss"
    if "\u23bf" in text[text.rfind(UNKNOWN_NEXT_MOVE):] or "\u25cf" in text[text.rfind(UNKNOWN_NEXT_MOVE) + 1:]:
        return False, "the pane printed more after the Unknown command reply"
    moving = cfs.output_moving(tid)
    if moving is not False:
        return False, "terminal output still moving" if moving else "terminal output could not be sampled"
    prep, prep_text = cfs.prepare_status()  # the survey wait and the sample above took seconds
    if prep != "clear":
        return False, prep_text
    raw = cfs.raw_tail(tid)
    # The same final look ready_to_type refuses on: an open usage-limit menu takes the
    # redirect's Enter as a choice, and prompt_state does not count a dim option label,
    # so a dim-labelled menu would read as an empty prompt just below.
    if raw is not None and limit_menu_open(cfs.ANSI_RE.sub("", raw)):
        return False, "Claude's usage-limit menu is open just before the send, so nothing is typed into it"
    state, typed = (cfs.prompt_state(raw, cols=cfs.wrap_cols(term)) if raw is not None
                    else ("unknown", "screen unreadable"))
    if state != "empty":
        return False, f"input prompt not empty ({state}: {str(typed)[:50]!r})"
    return True, ""


def nudged_panes(rows_path, out, res):
    """(full terminal ids, unresolved id prefixes) of the panes one
    nudge-stopped-sessions.py --send run typed /next-move into, in the order it
    sent them. Its --rows-out file names each send's full id at send time
    (action nudge, outcome done or sent_unconfirmed), so a pane the runner
    moved since still reaches the watch. That file's writer warns and never
    raises, so a NUDGED or SENT? line whose row is missing is matched against
    this pass's screen rows instead; a prefix neither resolves is returned
    unresolved. Reads no runner door."""
    events, _ = read_rows_file(rows_path) if rows_path else ([], 0)
    sent = [ev["terminal_id"] for ev in events if ev.get("action") == "nudge" and isinstance(ev.get("terminal_id"), str)
            and ev.get("action_outcome") in ("done", "sent_unconfirmed")]
    screened = [r["terminalId"] for r in res]
    unresolved = []
    for line in out.splitlines():
        parts = line.split()
        if len(parts) < 2 or parts[0] not in ("NUDGED", "SENT?") or any(t.startswith(parts[1]) for t in sent):
            continue
        hits = [t for t in screened if t.startswith(parts[1])]
        if len(hits) == 1:
            sent.append(hits[0])
        else:
            unresolved.append(parts[1])
    return list(dict.fromkeys(sent)), unresolved


def watch_nudged(rows_out, out, res, a, own):
    """aftercare() over the panes one nudge helper run sent /next-move to
    (nudged_panes), each with the Claude session this pass's screen read for
    it. `rows_out` is the --rows-out argument the run was given. A sent pane
    whose full id cannot be resolved cannot be watched, so it gets a PENDING row
    saying so. Returns the count that did not complete."""
    tids, unresolved = nudged_panes(rows_out[1] if len(rows_out) == 2 else None, out, res)
    for prefix in unresolved:
        print(f"  PENDING {prefix[:8]}  - sent, but neither its --rows-out row nor this pass's screen gives its full "
              "terminal id, so it was not watched; read the pane again with --report")
    watch = {}
    failures = aftercare(tids, a, own, sids={r["terminalId"]: r.get("claudeSessionId") for r in res}, watch=watch)
    merge_watch(rows_out, watch)
    return len(unresolved) + failures


def merge_watch(rows_out, watch):
    """Merge each pane's watch row into the nudge helper's own --rows-out row as
    detail.watch, rewriting that file. The row's action_outcome is never
    touched: apply_events lets the last event win, so a PENDING written as an
    outcome would overwrite the helper's read-back `done`. `rows_out` is the
    --rows-out argument pair the helper was given; nothing to merge, no file."""
    if len(rows_out) != 2 or not watch:
        return
    path = rows_out[1]
    try:
        with open(path, encoding="utf-8", errors="replace") as f:
            lines = f.read().splitlines()
    except OSError:
        return
    out = []
    for line in lines:
        try:
            row = json.loads(line)
        except ValueError:
            out.append(line)
            continue
        if isinstance(row, dict) and row.get("action") == "nudge" and row.get("terminal_id") in watch \
                and isinstance(row.get("detail"), dict):
            row["detail"] = dict(row["detail"], watch=watch[row["terminal_id"]])
            line = json.dumps(row, separators=(",", ":"))
        out.append(line)
    try:
        with open(path, "w", encoding="utf-8") as f:
            f.write("".join(ln + "\n" for ln in out))
    except OSError as e:
        print(f"WARNING: --rows-out {path}: the watch rows were not merged ({e})", file=sys.stderr)


# ---------------------------------------------------------------- names
# Claude Code's permission-mode indicators, as its status line draws them.
# Captures of 2.1.309 show "bypass permissions on", "accept edits on", "plan
# mode on", "manual mode on" and "don't ask on"; "auto mode on" is matched too,
# but no capture shows it. The right boundary keeps prose after an indicator
# ("bypass once", "auto mode only") from reading as the last one; on
# 2026-10-24 it dropped none of the 427 indicators in 104 live runner panes.
# That measurement covered bypass status lines only: every one of those panes
# was in bypass mode.
# The status-line glyph is not required: those panes carried only the bypass
# one, so whether the manual/plan glyph survives a redraw in the raw buffer is
# unmeasured.
MODE_LINE = re.compile(r"(bypass|accept\s*edits|plan\s*mode|auto\s*mode|manual\s*mode|don['\u2019]?t\s*ask)"
                       r"\s*(?:permissions\s*)?on(?![a-z])", re.I)
# An indicator folded to one word (case, spaces, apostrophe dropped) -> its mode.
MODE_WORDS = {"bypass": "bypass", "acceptedits": "accept edits", "planmode": "plan", "automode": "auto",
              "manualmode": "manual", "dontask": "don't ask"}
# The modes the runner never auto-accepts in: plan approval, and an explicit
# allow-list posture (plan
# 2026-10-23-runner-sessions-stop-at-permission-dialogs-so-accept-them-by-default-with-a-tenant-switch, D3).
NO_AUTO_ACCEPT = ("plan", "don't ask")
# permission_mode() when the pane's screen could not be read, which is not the
# same as a tail read with no indicator in it (None).
MODE_UNREAD = "UNKNOWN"
# session_hold() for a pane the runner no longer lists: not a permission hold.
NOT_LISTED = "terminal no longer listed"


def last_mode(text):
    """The mode of the LAST permission-mode indicator in `text` (a MODE_WORDS
    value), or None when there is none. A session switched out of a mode keeps
    the old status text in its scrollback, so the last indicator decides, not
    any one."""
    found = MODE_LINE.findall(text or "")
    return MODE_WORDS.get(re.sub(r"[\s'\u2019]", "", found[-1]).lower()) if found else None


def permission_mode(tid):
    """last_mode() of the pane's tail (None when it holds no indicator), or
    MODE_UNREAD when the screen cannot be read. The status line is redrawn
    differentially, so a short tail can miss it: a 30000-character tail held it
    on 40 of 44 STOPPED panes measured on 2026-10-18."""
    raw = cfs.raw_tail(tid, 30000)
    return MODE_UNREAD if raw is None else last_mode(cfs.ANSI_RE.sub("", raw))


def dial_verdict(dial):
    """(active, why) for a /health `permissionAutoAccept` value: active only
    when it reads answered == true and level == "on". Pure, so the selftest
    can pin it."""
    if not isinstance(dial, dict):
        return False, f"auto-accept dial not answered on (permissionAutoAccept is a {type(dial).__name__})"
    answered, level = dial.get("answered"), dial.get("level")
    if answered is True and level == "on":
        return True, ""
    return False, f"auto-accept dial not answered on (answered={answered!r}, level={level!r})"


def health_dial(body):
    """(active, why) for a GET /health body. Only a success envelope whose
    `data` object lacks `permissionAutoAccept` is a runner build without the
    dial; a missing or non-object `data`, or an error envelope, is UNKNOWN.
    Neither is active. Pure, so the selftest can pin it."""
    from envelope import require_key  # lib/ is on sys.path: close-finished-sessions.py put it there
    if not isinstance(body, dict) or body.get("success") is not True:
        return False, "auto-accept dial UNKNOWN (/health answered no success envelope)"
    try:
        data, _ = require_key(body, "data", "GET /health")
    except cfs.EnvelopeUnknown:
        data = None
    if not isinstance(data, dict):
        return False, f"auto-accept dial UNKNOWN (/health data is {type(data).__name__})"
    if "permissionAutoAccept" not in data:
        return False, ("auto-accept dial not answered on (/health has no permissionAutoAccept: "
                       "a runner build without it)")
    return dial_verdict(data["permissionAutoAccept"])


def auto_accept_dial():
    """(active, why) for the runner's permission auto-accept dial, read from
    GET /health once per run. Any read failure is UNKNOWN and not active."""
    try:
        return health_dial(cfs.read("/health", "."))
    except Exception as e:  # any failure, http.client's included, fails closed before a session is typed into
        return False, f"auto-accept dial UNKNOWN (/health unreadable: {str(e)[:80]})"


def name_hold(mode, hook, dial):
    """Why the name step must skip a session, or "" when /name may be typed.
    `mode` is permission_mode(), `hook` the terminal's `permissionRequestHook`
    (None when the field is missing), `dial` auto_accept_dial()'s (active, why).

    A bypass session is named, as it always was. Any other session is named
    only when the runner will answer a permission dialog /name raises: its
    mode is one the runner accepts in, its carrier registered the hook, and the
    dial reads answered on. Every condition that fails is named. Pure, so the
    selftest can pin every arm."""
    if mode == "bypass":
        return ""
    held = []
    if mode == MODE_UNREAD:
        held.append("permission mode UNKNOWN (the pane's screen could not be read)")
    elif mode is None:
        held.append("no permission-mode indicator in the pane's tail")
    elif mode in NO_AUTO_ACCEPT:
        held.append(f"{mode} mode (the runner never auto-accepts there)")
    if hook != "registered":
        held.append("auto-accept not registered for this session (permissionRequestHook "
                    + ("field missing: a runner build without it)" if hook is None else f"{hook!r})"))
    if not dial[0]:
        held.append(dial[1])
    return "; ".join(held)


def session_hold(tid, dial):
    """name_hold() for one pane: its status line and, outside bypass mode, its
    /terminals row. Raises when that row cannot be read; the caller holds."""
    mode = permission_mode(tid)
    if mode == "bypass":
        return ""
    term = next((t for t in cfs.terminals() if t["id"] == tid), None)
    if term is None:
        return NOT_LISTED
    return name_hold(mode, term.get("permissionRequestHook"), dial)


def custom_title(path):
    """The last /rename title recorded in a transcript, or None. /rename writes
    a `custom-title` record; the runner's resumeName falls back to Claude's own
    ai-title, so it cannot say whether a session was ever named."""
    title = None
    try:
        with open(path, encoding="utf-8", errors="replace") as f:
            for line in f:
                if '"custom-title"' not in line:
                    continue
                try:
                    e = json.loads(line)
                except ValueError:
                    continue
                if e.get("type") == "custom-title" and e.get("customTitle"):
                    title = e["customTitle"]
    except OSError:
        return None
    return title


def suggested_name(text):
    """The name in the last `/rename <name>` line of a /name reply, cleaned, or
    None when there is none or it is not safe to type into a prompt."""
    hits = RENAME_LINE.findall(text or "")
    if not hits:
        return None
    name = re.sub(r"\s+", " ", hits[-1].replace("`", "")).strip()
    if not name or len(name) > NAME_MAX or name[0] in "/<" or "<" in name or name.startswith("<"):
        return None
    return name


def turn_done(tid, term, row, sent_ms):
    """(done, final_text): the reply to a prompt sent at `sent_ms` is written
    and the pane is back at an empty, idle prompt. `term` and `row` are the
    pane's rows in the name poll's /terminals and registry reads for this
    round; the prompt is replayed at the /terminals row's width."""
    tx = cfs.transcript_facts(row) if row else None
    if not tx or not tx.get("final_text_at") or tx["final_text_at"] < sent_ms or tx.get("pending_tool"):
        return False, ""
    raw = cfs.raw_tail(tid)
    if raw is None or cfs.running_turn(cfs.ANSI_RE.sub("", raw)) or \
            cfs.prompt_state(raw, cols=cfs.wrap_cols(term))[0] != "empty":
        return False, ""
    return True, tx.get("final_text") or ""


def hold_line(tid, dial):
    """Why /name must not be typed into this pane, or "" when it may be. The
    one place the hold is worded, so a report and a run cannot disagree about it.
    Reads only; any failure, http.client's included, holds the session."""
    try:
        hold = session_hold(tid, dial)
    except Exception as e:
        hold = f"UNKNOWN: the pane or its /terminals row could not be read ({str(e)[:80]})"
    if not hold:
        return ""
    return hold if hold == NOT_LISTED else f"/name could stop at a permission dialog: {hold}"


def name_report(targets):
    """The report-mode name step: the hold check a run applies, so a report names
    only the sessions a run would, and says why it would skip the rest."""
    dial = auto_accept_dial() if targets else (False, "")
    for r in targets:
        why = hold_line(r["terminalId"], dial)
        verb, tail = ("would skip", f" - {why}") if why else ("would name", "")
        print(f"  {verb} {r['terminalId'][:8]}  {r['tab']:<14.14}  {r['name'][:50]}{tail}")


def name_sessions(targets, a, own, outcomes=None):
    """Run /name in each target, then type the /rename line it suggests.
    Returns (named terminal ids, failures). `outcomes`, when given, receives
    the pass-ledger outcome of each row the poll settled itself (a pane gone
    after its limit menu), which PASS.named prefers to its own reading; such
    a row counts as a failure, as the limit step and the watch count it."""
    outcomes = {} if outcomes is None else outcomes
    sent = {}  # tid -> (sent_ms, transcript path, row)
    failures = 0
    dial = auto_accept_dial() if targets else (False, "")
    for r in targets:
        tid = r["terminalId"]
        # /name runs git and gh. Outside bypass mode a session can stop at a
        # permission dialog for one of them, and triage would leave that dialog
        # open in a session it does not own, so such a session is named only
        # when the runner answers its dialogs (name_hold). Checked first, so it
        # adds nothing to the gap between the empty-prompt check and the send.
        why = hold_line(tid, dial)
        if why:
            print(f"  SKIPPED {tid[:8]}  {r['name'][:50]} - {why}")
            continue
        try:
            ok, msg, tx = ready_to_type(tid, a.idle_min, a.cooldown_hours, own)
        except Exception as e:  # http.client's too: nothing is sent, and the run goes on
            ok, msg, tx = False, f"UNKNOWN at re-screen, not sent: {e}", None
        if not ok or not (tx or {}).get("path"):
            failures += 1
            print(f"  SKIPPED {tid[:8]}  {r['name'][:50]} - {msg or 'no transcript to read back from'}")
            continue
        at = time.time() * 1000
        posted, err = submit(tid, "/name")
        if err:
            failures += 1
            print(f"  {'SENT?  ' if posted else 'SKIPPED'} {tid[:8]}  {r['name'][:50]} - /name: {err}")
            continue
        sent[tid] = (at, tx["path"], r)
    named, ran, deadline, read_err = [], set(), time.time() + a.name_timeout, None
    while sent and time.time() < deadline:
        time.sleep(5)
        # One /terminals read and one registry read per round, shared by every
        # pane: a registry read is slow on a loaded runner, so a read per pane
        # could outlast --name-timeout. A round whose read fails is read
        # again on the next one.
        try:
            terms = {t["id"]: t for t in cfs.terminals()}
            rows = cfs.open_rows()
        except Exception as e:  # http.client's too
            read_err = e
            continue
        read_err = None
        keys_before = dict(KEYS_WRITTEN)
        for tid, (at, path, r) in list(sent.items()):
            try:
                result = poll_one(tid, at, path, r, ran, a, own, terms, rows)
            except Exception as e:  # http.client's too: reported SENT?, and the run goes on
                keyed = KEYS_WRITTEN.get(tid, 0) > keys_before.get(tid, 0)
                result = ("SENT?  ", r["name"], (f"/name was typed; a key went into its usage-limit menu and the "
                                                 f"call then raised, so nothing more is typed: {e}") if keyed else
                          f"/name was typed; a runner read failed before the title was read back: {e}")
            if result is None:
                continue
            del sent[tid]
            label, shown, msg, *settled = result
            failures += label in ("FAILED ", "SENT?  ") or bool(settled)
            named += [tid] if label == "NAMED  " else []
            if settled:
                outcomes[tid] = settled[0]
            print(f"  {label} {tid[:8]}  {shown[:50]} - {msg}")
    for tid, (_, _, r) in sent.items():
        failures += 1
        why = (f"/name still running after {a.name_timeout}s, or waiting at a dialog" if read_err is None else
               f"/name was typed; the runner could not be read before the title was read back ({str(read_err)[:120]})")
        print(f"  SENT?   {tid[:8]}  {r['name'][:50]} - {why}; not renamed")
    return named, failures


def poll_one(tid, at, path, r, ran, a, own, terms, rows):
    """One look at a session /name was typed into. `terms` ({id: /terminals
    row}) and `rows` (the registry) are the round's reads, shared by every pane
    it polls. None while it is still working; otherwise (label, name shown,
    message[, outcome]), after typing the /rename when the reply suggested
    one; the fourth item is a pass-ledger outcome the poll settled itself. A
    usage-limit menu means the runner should move the session to another
    account; that is waited for: HANDED when it moves, GONE when the pane
    closes with its session nowhere (failed, or unknown with no session id, as
    the limit step and the watch record it). When it does not move, the menu's
    wait option is chosen by its text (dismiss_open_menu): WAITING once Claude
    shows its limit-wait banner, SENT? when that cannot be read, FAILED
    otherwise."""
    if tid not in terms:
        return "GONE   ", r["name"], "the pane closed while /name ran"
    if limit_menu_open(screen_text(tid, chars=None) or ""):
        # The session the screen read for the pane, as the watch after a send uses.
        sid = r.get("claudeSessionId") or session_id(rows, tid)
        state, msg = await_handoff(tid, sid)
        if state == "gone":  # read as the limit step and the watch read it, and its outcome settled here
            return "GONE   ", r["name"], msg, "failed" if sid else "unknown"
        return {"handed": "HANDED ", "waiting": "WAITING", "sent": "SENT?  "}.get(state, "FAILED "), r["name"], msg
    if tid not in ran:
        row = rows.get(tid)
        tx = cfs.transcript_facts(row) if row else None
        p_at, text = (tx or {}).get("last_prompt"), (tx or {}).get("last_prompt_text") or ""
        if p_at and p_at >= at - 1000 and NAME_RAN.search(text):
            ran.add(tid)
        elif time.time() * 1000 - at > 60000:
            return "SENT?  ", r["name"], "/name did not run within 60s"
        return None
    done, reply = turn_done(tid, terms[tid], rows.get(tid), at)
    if not done:
        return None
    # /name queues `/rename <name>` into its own pane, which Claude Code runs
    # as the turn ends. Targets had no title, so any title now is that one.
    for _ in range(10):
        title = custom_title(path)
        if title:
            return "NAMED  ", title, "read back: the session's own /name set the title"
        time.sleep(2)
    # It could not queue it (no runner pane, a held prompt): type the line its
    # reply printed instead.
    name = suggested_name(reply)
    if name is None:
        return "FAILED ", r["name"], "no title after /name, and its reply has no usable /rename line"
    ok, msg = rename_one(tid, path, name, a, own)
    return ("NAMED  " if ok else "FAILED "), name, msg


def rename_one(tid, path, name, a, own):
    """Type `/rename <name>` and read the title back. The idle floor is off for
    the re-screen: the only recent activity is the /name turn this run started,
    and every other check (shells, running turn, moving output, empty prompt)
    still applies."""
    ok, msg, _ = ready_to_type(tid, 0, a.cooldown_hours, own)
    if not ok:
        return False, f"not renamed: {msg}"
    _, err = submit(tid, f"/rename {name}")
    if err:
        return False, f"/rename: {err}"
    for _ in range(10):
        time.sleep(2)
        if custom_title(path) == name:
            return True, "read back: transcript title set"
    return False, "/rename sent; read back: title not in the transcript after 20s"


def tab_pages(pages, names):
    """({pageId, ..} of every tab whose name matches one of `names`, [names no
    tab carries]). A name matches whole, ignoring case and surrounding space, so
    every tab sharing a name is selected. Pure, so the selftest can pin it."""
    def key(n):
        return n.strip().casefold()
    hit = {pid for pid, n in pages.items() if key(n) in {key(x) for x in names}}
    found = {key(pages[pid]) for pid in hit}
    return hit, [x for x in names if key(x) not in found]


# ---------------------------------------------------------------- steps
def run_helper(script, args):
    """Run a helper beside this file, echo its output, return (exit, stdout)."""
    p = subprocess.run([sys.executable, os.path.join(_here, script), *args],
                       capture_output=True, text=True, encoding="utf-8", errors="replace")
    for line in (p.stdout + p.stderr).splitlines():
        print("  " + line)
    return p.returncode, p.stdout


def common(a):
    return (["--idle-min", str(a.idle_min)] + (["--only", a.only] if a.only else [])
            + (["--port", a.port] if a.port else []))


CLOSE_REFUSED_UNREADABLE = ("close-finished-sessions.py --close will refuse: GET /restart-readiness is unreadable, "
                            "so nothing closes")


def would_close(res, ready_err=None):
    """The rows close-finished-sessions.py --close would close at screen time:
    each row's close-screen verdict (nss.screen keeps it as r["screen"]) in that
    script's own CLOSABLE set, so the report predicts what the closer does.
    With readiness unreadable (`ready_err` set) the closer refuses --close
    outright, EXITED-FINISHED rows included, so none would close."""
    return [] if ready_err else [r for r in res if r["screen"] in cfs.CLOSABLE]


def list_custody(res):
    """Print, for the operator, each row the close screen read CUSTODY: finished,
    but its directory is not a linked worktree (a primary checkout, or no
    repository without the runner's proof that its recorded trees are clean) or
    could not be read (served finished-criteria condition 3). No step closes or nudges such a row, so the close step names every one,
    as the nudge step names STUCK, in report and act mode alike."""
    for r in res:
        if r["screen"] == "CUSTODY":
            why = next((x for x in r.get("reasons") or [] if x.startswith("custody")), "; ".join(r.get("reasons") or []))
            print(f"  CUSTODY      {r['terminalId'][:8]}  {r['tab']:<14.14}  {r['name'][:50]} - {why[:300]}; "
                  "for the operator")


def operator_rows(res):
    """(label, row) for each row the nudge step lists before it sends: STUCK and
    a HELD row carrying a finish_stranded code (a finished session a screen
    rule holds, cfs.stranded_code), which are never nudged and are for the
    operator, and CONTRADICTED, which is nudged so /next-move reconciles it.
    Pure."""
    out = []
    for r in res:
        if r["verdict"] == "STUCK":
            out.append(("STUCK", r))
        elif r["verdict"] == "HELD" and r.get("reason_code"):
            out.append(("HELD", r))
        elif r["verdict"] == "STOPPED" and r.get("screen") == "CONTRADICTED":
            out.append(("CONTRADICTED", r))
    return out


def layout_argv(a, pages, res, skip, ready_err=None):
    """The layout step's argv for runner-layout.py. In report mode it previews
    the trim after this run's own predicted closes: the close step's would-close
    terminals (would_close) go in as --assume-closed. An act pass passes none
    (its close step has already run, so /terminals lists only what is left),
    and neither does a pass whose close step is skipped, which closes nothing.
    Nor does a pass whose readiness read failed (`ready_err`): the closer would
    refuse. `pages` is the page ids under --only (empty: every page). Plan
    2026-11-07-triage-sessions-ten-gaps-from-an-every-page-act-run, Phase 7."""
    where = ["--page", ",".join(pages)] if pages else ["--all-pages"]
    closing = [] if a.act or "close" in skip else [r["terminalId"] for r in would_close(res, ready_err)]
    return (["fit", *where, "--trim-only"] + ([] if a.act else ["--dry-run"])
            + (["--assume-closed", ",".join(closing)] if closing else []) + (["--port", a.port] if a.port else []))


def runner_closes(a):
    """The close step on a runner that decides about its finished sessions
    itself: runner-closing.py, which prints the runner's list and, with --act,
    asks it to close. Returns whether that helper failed, or None on an older
    runner, where this script's own close step runs. A runner that gives no
    usable answer is not an older one: the helper says so and closes nothing."""
    if nss.runner_list().state == nss.runner_closing.OLDER:
        return None
    print("\n== close (the runner decides)")
    argv = ["--close", *PASS.rows_out("close")] if a.act else []
    code, _ = run_helper("runner-closing.py", argv + (["--only", a.only] if a.only else [])
                         + (["--port", a.port] if a.port else []))
    PASS.step("close", by="runner", exit=code)
    return code not in (0, 5)  # 5: none of the terminals under --only is on the runner's list


def close_argv(a, rows_out=()):
    """The close step's argv for close-finished-sessions.py. The selftest parses
    it with that script's own parser (cfs.build_parser), so a flag the helper
    does not take fails CI here instead of the first acting pass."""
    return ["--close"] + common(a) + list(rows_out)


# Everything this script calls on its two imported siblings. The selftest
# checks they still exist, so a rename there fails CI here rather than at the
# first --act run.
USES_NSS = ("judge", "row_facts", "runner_closing", "runner_list", "runner_refusal", "screen", "external_signals",
            "STOPPED_FROM")
USES_CFS = ("API", "ANSI_RE", "CLOSABLE", "print_stranded", "EnvelopeUnknown", "READ_ERRORS", "build_parser", "classify", "codes_of",
            "git_rev_parse_dirs", "live_session_ids", "load", "open_rows", "output_moving", "page_names",
            "prepare_status", "proc_facts", "proc_table", "prompt_state", "raw_tail", "read", "readiness",
            "running_turn", "finish_since", "terminals", "transcript_facts", "wrap_cols")


def selftest_prepare_hold():
    """main() --act under each prepare verdict, every door stubbed and nothing
    able to type; then ready_to_type under a prepare that started mid-run.
    Returns the number of failures."""
    import contextlib
    import io
    g = globals()
    failures = 0
    # nss.screen keeps every row's close-screen verdict as "screen"; the close step reads it.
    limited = {"terminalId": "l1", "verdict": "LIMITED", "screen": "LIMITED", "tab": "x", "name": "n", "reasons": []}
    stopped = {"terminalId": "s1", "verdict": "STOPPED", "screen": "ACTIVE", "tab": "x", "name": "n", "reasons": []}
    class Recorder:
        def __getattr__(self, _name):
            return lambda *a, **k: []
    keys_g = ("PASS", "run_helper", "hand_off_limited", "name_sessions", "aftercare", "custom_title", "screen_text",
              "write_keys", "ready_to_type", "limit_menu_open", "account_headroom")
    keys_cfs = ("prepare_status", "terminals", "open_rows", "transcript_facts", "readiness", "classify", "proc_table",
                "output_moving", "raw_tail")
    keys_nss = ("screen", "external_signals", "judge", "row_facts", "runner_refusal")
    saved_g = {k: g[k] for k in keys_g}
    saved_cfs = {k: getattr(cfs, k) for k in keys_cfs}
    saved_nss = {k: getattr(nss, k) for k in keys_nss}
    saved_argv = sys.argv
    acted = []
    try:
        g["PASS"] = Recorder()
        g["run_helper"] = lambda script, args: (acted.append(script.split("-")[0]) or (0, ""))
        g["hand_off_limited"] = lambda *a, **k: (acted.append("limit") or 0)
        g["name_sessions"] = lambda *a, **k: (acted.append("name") or ([], 0))
        g["aftercare"] = lambda *a, **k: 0
        g["custom_title"] = lambda path: None
        cfs.terminals = lambda: []
        cfs.open_rows = lambda: {"s1": {}}
        cfs.transcript_facts = lambda row: {"path": "p"}
        nss.screen = lambda *a, **k: ([limited, stopped], [], None)
        for prep, want_rc, want in ((("held", "held text"), 0, ["close"]),
                                    (("unknown", "unknown text"), 3, []),
                                    (("clear", ""), 0, ["close", "limit", "name", "nudge"])):
            acted.clear()
            cfs.prepare_status = lambda prep=prep: prep
            sys.argv = ["triage-sessions.py", "--act", "--skip", "layout"]
            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                rc = main()
            if rc != want_rc or acted != want:
                print(f"FAIL main --act under prepare {prep[0]}: rc {rc}, acted {acted}; want rc {want_rc}, {want}")
                failures += 1
        # ready_to_type: a prepare that started after the pass's read stops it
        # before the final prompt look, whichever verdict the row is wanted in.
        cfs.terminals = lambda: [{"id": "t1"}]
        cfs.readiness = lambda: ({}, None)
        cfs.open_rows = lambda: {"t1": {}}
        cfs.classify = lambda *a: ("ACTIVE", [])
        cfs.proc_table = lambda: {}
        cfs.transcript_facts = lambda row: None
        nss.external_signals = lambda *a: None
        nss.row_facts = lambda *a: {}
        cfs.prepare_status = lambda: ("held", "held text")
        cfs.output_moving = lambda tid: False
        def tail(tid):
            raise AssertionError("the final prompt look reached under a held prepare")
        cfs.raw_tail = tail
        for want in ("STOPPED", "LIMITED"):
            nss.judge = lambda *a, want=want: (want, [])
            ok, msg, _ = ready_to_type("t1", 0, 48, "", want=want)
            if ok or "held text" not in msg:
                print(f"FAIL ready_to_type({want}) under a mid-run prepare: {ok} {msg!r}")
                failures += 1
        # So does the runner's own list, read at that moment.
        cfs.prepare_status = lambda: ("clear", "")
        nss.runner_refusal = lambda tid: f"the runner closes {tid} next"
        for want in ("STOPPED", "LIMITED"):
            nss.judge = lambda *a, want=want: (want, [])
            ok, msg, _ = ready_to_type("t1", 0, 48, "", want=want)
            if ok or "the runner closes t1 next" not in msg:
                print(f"FAIL ready_to_type({want}) against the runner's list: {ok} {msg!r}")
                failures += 1
        cfs.prepare_status = lambda: ("held", "held text")
        # No key reaches a pane under a prepare: not the redirect's survey key,
        # and not the Esc the limit step sends to an open menu.
        keys = []
        g["write_keys"] = lambda tid, data: keys.append(data)
        g["screen_text"] = lambda tid, chars=3000: UNKNOWN_NEXT_MOVE + " " + SURVEY
        ok, msg = ready_for_redirect("t1", {"id": "t1"})
        if ok or "held text" not in msg or keys:
            print(f"FAIL ready_for_redirect under a prepare: {ok} {msg!r}, keys {keys}")
            failures += 1
        # A prepare that starts between the redirect's two reads stops it too.
        reads = iter([("clear", ""), ("held", "held text")])
        cfs.prepare_status = lambda: next(reads)
        g["screen_text"] = lambda tid, chars=3000: UNKNOWN_NEXT_MOVE
        ok, msg = ready_for_redirect("t1", {"id": "t1"})
        if ok or "held text" not in msg:
            print(f"FAIL ready_for_redirect under a prepare started mid-check: {ok} {msg!r}")
            failures += 1
        cfs.prepare_status = lambda: ("held", "held text")
        g["screen_text"] = lambda tid, chars=3000: UNKNOWN_NEXT_MOVE + " " + SURVEY
        g["limit_menu_open"] = lambda text: True
        g["ready_to_type"] = lambda *a, **k: (False, "held text", None)
        with contextlib.redirect_stdout(io.StringIO()):
            saved_g["hand_off_limited"]([limited], argparse.Namespace(idle_min=0, cooldown_hours=48), "")
        if keys:
            print(f"FAIL hand_off_limited sent keys under a prepare: {keys}")
            failures += 1
        # Nor into a tab the runner's own list keeps a prompt out of, with an account left or none.
        cfs.prepare_status = lambda: ("clear", "")
        nss.runner_refusal = lambda tid: f"the runner closes {tid} next"
        for headroom in (True, False):
            g["account_headroom"] = lambda headroom=headroom: headroom
            outcomes = {}
            with contextlib.redirect_stdout(io.StringIO()):
                saved_g["hand_off_limited"]([limited], argparse.Namespace(idle_min=0, cooldown_hours=48), "", outcomes)
            if keys or list(outcomes.values()) != ["skipped"]:
                print(f"FAIL hand_off_limited against the runner's list (headroom {headroom}): keys {keys}, {outcomes}")
                failures += 1
    finally:
        sys.argv = saved_argv
        g.update(saved_g)
        for k, v in saved_cfs.items():
            setattr(cfs, k, v)
        for k, v in saved_nss.items():
            setattr(nss, k, v)
    return failures


def selftest_name_outcomes():
    """main() --act with only the name step doing work: the outcomes name_sessions
    settles itself reach PASS.named, which prefers them to its own reading of what
    submit() recorded (a row it settled "failed" would otherwise read as done or
    sent_unconfirmed). Every door is stubbed and nothing can type. Returns failures."""
    import contextlib
    import io
    g = globals()
    stopped = {"terminalId": "n1", "verdict": "STOPPED", "screen": "ACTIVE", "tab": "x", "name": "n", "reasons": []}
    got = []

    class Recorder:
        def named(self, targets, named, typed, outcomes=None):
            got.append((list(targets), dict(outcomes) if outcomes is not None else None))

        def __getattr__(self, _name):
            return lambda *a, **k: []
    keys_g = ("PASS", "run_helper", "name_sessions", "custom_title")
    saved_g = {k: g[k] for k in keys_g}
    saved_cfs = {k: getattr(cfs, k) for k in ("prepare_status", "terminals", "open_rows", "transcript_facts")}
    saved_screen, saved_argv = nss.screen, sys.argv

    def fake_name_sessions(targets, a, own, outcomes=None):
        outcomes["n1"] = "failed"
        return [], 1
    try:
        g["PASS"], g["run_helper"] = Recorder(), lambda script, args: (0, "")
        g["name_sessions"], g["custom_title"] = fake_name_sessions, lambda path: None
        cfs.prepare_status, cfs.terminals = lambda: ("clear", ""), lambda: []
        cfs.open_rows, cfs.transcript_facts = lambda: {"n1": {}}, lambda row: {"path": "p"}
        nss.screen = lambda *a, **k: ([dict(stopped)], [], None)
        sys.argv = ["triage-sessions.py", "--act", "--skip", "close,limit,layout"]
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            main()
    finally:
        sys.argv = saved_argv
        nss.screen = saved_screen
        g.update(saved_g)
        for k, v in saved_cfs.items():
            setattr(cfs, k, v)
    if not got or got[0][1] != {"n1": "failed"}:
        print(f"FAIL the name step's settled outcomes did not reach PASS.named: {got}")
        return 1
    return 0


# Usage-limit menu screens for the wait-option selftest, ANSI-stripped as screen_text returns them.
# MEASURED, pane 6cbe5e90, 2026-11-14 (Linux, 114 columns): the stripper drops the cursor moves the
# renderer draws between words, so the wait row reads "Waithere,thencontinue...".
WAIT_MENU_JOINED = ("Waiting for 2 background agents to finish\rBackground task update waiting while this panel is "
                    "open\r" + "▔" * 40 + "\rWhat do you want to do?\r❯1. Stop and wait for limit to reset\r"
                    "2. Waithere,thencontinueautomaticallyatNov15,4pm\r3. Switchtousagecredits\r"
                    "Enter to confirm · Esc to cancel")
# MEASURED, pane 14446fc0, 2026-11-14: a credits-required account's third option.
WAIT_MENU_FUNDS = ("▔" * 40 + "\r   What do you want to do?\r\r   ❯ 1. Stop and wait for limit to reset\r"
                   "   2. Wait here, then continue automatically at Nov 18, 6pm\r"
                   "3. Addfundstocontinuewithusagecredits\r\r   Enter to confirm · Esc to cancel\r\r\r\r\r")
# MEASURED, pane 05cce5b3, 2026-11-14: a narrow pane draws only option 1.
WAIT_MENU_NARROW = ("▔" * 40 + "\rWhat do you want to do?\r❯1. Stop and wait for limit to reset\r"
                    "Enter to confirm · Esc to cancel")


def selftest_wait_option():
    """wait_option_digit, wait_armed, account_headroom and the pass ledger's
    limit-step detail, over measured and SYNTHETIC screens; then choose_wait
    over a stubbed pane. Returns (failures, cells)."""
    bad = []
    q, h = "What do you want to do?\r❯1. Stop and wait for limit to reset\r", "Enter to confirm · Esc to cancel"
    cases = [
        ("the measured background-subagent menu", cfs.LIMIT_MENU_SCREEN, "2", False),
        ("the measured joined-words menu", WAIT_MENU_JOINED, "2", False),
        ("the measured add-funds menu", WAIT_MENU_FUNDS, "2", False),
        ("the measured narrow menu", WAIT_MENU_NARROW, None, False),
        ("the raw menu, dim label", cfs.ANSI_RE.sub("", cfs.LIMIT_MENU_RAW_DIM), "2", False),
        ("full width, 1000 columns", cfs.limit_menu_full_width(1000), "2", False),
        # SYNTHETIC from here: the 2.1.304 bundle's other layouts.
        ("credits as option 2, no wait row", q + "2. Switch to usage credits\r" + h, None, False),
        ("credits first, wait row third", q + "2. Switch to usage credits\r3. Wait here, then continue "
         "automatically at Nov 18, 9pm\r" + h, "3", False),
        ("two wait rows", q + "2. Wait here, then continue automatically shortly\r3. Wait here, then continue "
         "automatically at 9pm\r" + h, None, False),
        ("a digit labelling two rows", q + "2. Wait here, then continue automatically shortly\r2. Switch to usage "
         "credits\r" + h, None, False),
        ("a non-matching wait label", q + "2. Resume when the limit resets\r" + h, None, False),
        ("a narrow menu under an older menu's wait row", WAIT_MENU_JOINED + "\r⏺ x\r" + WAIT_MENU_NARROW, None,
         False),
        ("already armed", q + "2. Don’t continue automatically\r3. Switch to usage credits\r" + h, None, True),
        ("a menu left in scrollback", cfs.LIMIT_MENU_SCREEN + "\r⏺ later output\r❯ ", None, False),
        ("the armed banner, no menu", "✻ Waiting\rUsage limit reached · continuing automatically at Nov 18, "
         "9pm · esc to cancel\r❯ ", None, True),
        ("the banner, then cancelled", "Continuing automatically at 9pm · esc to cancel\rAutomatic continue "
         "cancelled · /rate-limit-options to re-arm\r❯ ", None, False),
        ("the banner, then the resumed turn's output", "Continuing automatically at 9pm · esc to cancel\r"
         "⏺ Resumed and ran the tests.\r❯ ", None, False),
        ("the goal-mode banner", "✻ Waiting\rGoal paused · usage limit reached · continues "
         "automatically when it resets\r❯ ", None, True),  # SYNTHETIC: the 2.1.304 bundle's words
        ("the banner, then a running turn", "Continuing automatically at 9pm · esc to cancel\r"
         "✻ Working… (esc to interrupt)", None, False),
        ("a banner older than the window", "Continuing automatically at 9pm · esc to cancel\r" + "x" * 3100,
         None, False),
        ("the banner, then a new limit message", "Continuing automatically at 9pm · esc to cancel\r"
         "You've hit your weekly limit · resets 4pm (Europe/Berlin)\r❯ ", None, False),
        ("the armed banner on a 1000-column pane", "".join(
            r.ljust(1000) for r in ("✻ Waiting", "Usage limit reached · continuing automatically at Nov 18, "
                                    "9pm · esc to cancel", "❯ ", "", "")), None, True),
        ("no menu, no banner", "❯ ", None, False),
    ]
    for name, text, digit, armed in cases:
        if wait_option_digit(text) != digit or wait_armed(text) != armed:
            bad.append(f"{name}: wait_option_digit {wait_option_digit(text)!r}, wait_armed {wait_armed(text)}; "
                       f"want {digit!r}, {armed}")
    # account_headroom: the runner's exhaustion predicate, and UNKNOWN for every read that is no answer.
    real_read = cfs.read
    ok = {"status": "allowed", "utilization": 0.07, "session_utilization": None, "error": None}
    warn = {"status": "allowed_warning", "utilization": 0.97, "session_utilization": None, "error": None}
    out = {"status": "rejected", "utilization": 1.0, "session_utilization": None, "error": "API error (429)"}
    unprobed = {"status": None, "utilization": 1.0}
    session_out = {"status": "allowed", "utilization": 0.1, "session_utilization": 0.995, "error": None}

    def raises(*_a, **_k):
        raise OSError("connection refused")
    reads = [("one account allowed", [out, ok], True), ("an allowed_warning account under 0.99", [out, warn], True),
             ("every account exhausted", [out, unprobed, session_out], False), ("no accounts", [], None),
             ("data not a list", {"x": 1}, None), ("a row not an object", [out, "x"], None), ("the read raises", raises, None),
             ("a non-numeric utilization", [out, dict(ok, utilization="x")], None),
             ("every probe errored with no HTTP status", [dict(ok, error="timeout"), dict(ok, error="connection refused")], None),
             ("every account a 429", [out, dict(out, label="b")], False),
             ("utilization exactly 0.99", [dict(ok, utilization=0.99)], False),
             ("an exceeded status", [dict(ok, status="limit_exceeded")], False),
             ("exhausted, beside one unmeasured", [out, dict(ok, error="timeout")], None)]
    try:
        for name, data, want in reads:
            cfs.read = data if callable(data) else (lambda path, key, timeout=60, data=data: data)
            if account_headroom() is not want:
                bad.append(f"account_headroom, {name}: {account_headroom()!r}, want {want!r}")
    finally:
        cfs.read = real_read
    # The pass ledger tells a WAITING limit row from a HANDED one by its detail.
    rec = PassRecorder()
    LIMIT_DETAIL["w0000001"] = {"limit_step": "waiting", "why": "x"}
    try:
        rec.handed_off([{"terminalId": "w0000001"}, {"terminalId": "h0000001"}],
                       {"w0000001": "done", "h0000001": "done"})
    finally:
        LIMIT_DETAIL.pop("w0000001", None)
    rows = rec.events[-1][2]
    if rows != [{"terminal_id": "w0000001", "action": "limit_handoff", "action_outcome": "done",
                 "detail": {"limit_step": "waiting", "why": "x"}},
                {"terminal_id": "h0000001", "action": "limit_handoff", "action_outcome": "done"}]:
        bad.append(f"the limit step's ledger rows: {rows}")
    # choose_wait over a stubbed pane: the digit read off the live screen, one key at most, and the
    # verdict read back. The screen after the key: the banner, nothing, a menu still open, a dialog.
    g = globals()
    saved = {k: g[k] for k in ("screen_text", "write_keys", "time")}
    saved_prep, saved_refusal = cfs.prepare_status, nss.runner_refusal
    banner = "Usage limit reached · continuing automatically at Nov 15, 4pm · esc to cancel\r❯ "
    dialog = "Do you want to proceed?\r❯1. Yes\r2. No\r\rEsc to cancel · Tab to amend"  # MEASURED, 6cbe5e90
    runs = [("banner", WAIT_MENU_JOINED, WAIT_MENU_JOINED + "\r" + banner, ("clear", ""), "waiting", [b"2"]),
            ("a dialog took the screen", WAIT_MENU_JOINED, dialog, ("clear", ""), "sent", [b"2"]),
            ("still open", WAIT_MENU_FUNDS, WAIT_MENU_FUNDS, ("clear", ""), "failed", [b"2"]),
            ("narrow", WAIT_MENU_NARROW, WAIT_MENU_NARROW, ("clear", ""), "fallback", []),
            ("already armed", q + "2. Don't continue automatically\r" + h, banner, ("clear", ""), "armed", []),
            ("held by a prepare", WAIT_MENU_JOINED, banner, ("preparing", "p"), "held", []),
            ("a tab the runner's list keeps a prompt out of", WAIT_MENU_JOINED, banner, ("clear", ""), "held", []),
            ("menu gone", "❯ ", "❯ ", ("clear", ""), "closed", []),
            ("screen unreadable", None, None, ("clear", ""), "unread", []),
            ("an old banner before the answered menu", banner + "\r" + WAIT_MENU_JOINED,
             banner + "\r" + WAIT_MENU_JOINED + "\r" + dialog, ("clear", ""), "sent", [b"2"]),
            ("a banner with no wait row after the key", WAIT_MENU_JOINED, banner.replace("\r❯ ", "") + "\r" + dialog,
             ("clear", ""), "sent", [b"2"])]
    try:
        for name, before, after, prep, want, keys in runs:
            keyed = []
            g["screen_text"] = lambda tid, chars=3000, keyed=keyed, before=before, after=after: after if keyed else before
            g["write_keys"] = lambda tid, k, keyed=keyed: keyed.append(k)
            g["time"] = FakeClock()
            cfs.prepare_status = lambda prep=prep: prep
            nss.runner_refusal = lambda tid, name=name: "the runner closes it next" if "runner's list" in name else None
            got = choose_wait("t", {})[0]
            if got != want or keyed != keys:
                bad.append(f"choose_wait, {name}: {got!r} with keys {keyed}; want {want!r} with {keys}")
    finally:
        for k, v in saved.items():
            g[k] = v
        cfs.prepare_status, nss.runner_refusal = saved_prep, saved_refusal
    for line in bad:
        print(f"FAIL wait option: {line}")
    return len(bad), len(cases) + len(reads) + 1 + len(runs)


def selftest_redirect_menu():
    """ready_for_redirect's final look refuses an open usage-limit menu whose option
    label is dim (prompt_state reads that screen as an empty prompt), as ready_to_type
    does, and still passes a plain idle prompt. Every runner read is stubbed. Returns failures."""
    g = globals()
    failures = 0
    saved_g = {k: g[k] for k in ("screen_text", "write_keys")}
    saved_cfs = {k: getattr(cfs, k) for k in ("prepare_status", "output_moving", "raw_tail", "wrap_cols")}
    try:
        g["screen_text"], g["write_keys"] = lambda tid, chars=3000: UNKNOWN_NEXT_MOVE, lambda tid, data: None
        cfs.prepare_status, cfs.output_moving = lambda: ("clear", ""), lambda tid: False
        cfs.wrap_cols = lambda term: None
        idle = "\x1b[10;1H\u276f \x1b[10;3H\x1b[?25h"
        for case, raw, want_ok in (("a dim-labelled menu", cfs.LIMIT_MENU_RAW_DIM, False), ("the plain menu", cfs.LIMIT_MENU_RAW, False),
                                   ("an idle prompt", idle, True)):
            cfs.raw_tail = lambda tid, raw=raw: raw
            ok, msg = ready_for_redirect("t1", {"id": "t1"})
            if ok != want_ok or (not ok and "usage-limit menu is open" not in msg):
                print(f"FAIL ready_for_redirect on {case}: {ok} {msg!r}, want ok={want_ok}")
                failures += 1
    finally:
        g.update(saved_g)
        for k, v in saved_cfs.items():
            setattr(cfs, k, v)
    return failures


def typing_steps_held(prep, skip):
    """The steps a restart prepare holds, in run order. Pure. These three type
    into a pane: /next-move would end a paused session's pause, and on a LIMITED
    row it would hand the session to another account, which the prepare promises
    not to do. Closing finished tabs and trimming grids type nothing."""
    return [s for s in ("limit", "name", "nudge") if s not in skip] if prep == "held" else []


def selftest():
    # No case reads a real runner: to every one of them it is an older one.
    nss.runner_list = lambda: nss.runner_closing.Answer(nss.runner_closing.OLDER, why="selftest")
    failures = 0
    for prep, skip, want in (("held", set(), ["limit", "name", "nudge"]), ("held", {"name"}, ["limit", "nudge"]),
                             ("clear", set(), []), ("unknown", set(), [])):
        if typing_steps_held(prep, skip) != want:
            print(f"FAIL typing_steps_held({prep!r}, {skip!r}) = {typing_steps_held(prep, skip)}, want {want}")
            failures += 1
    for mod, names in ((nss, USES_NSS), (cfs, USES_CFS)):
        for missing in [n for n in names if not hasattr(mod, n)]:
            print(f"FAIL {mod.__name__}.{missing} no longer exists")
            failures += 1
    modes = [("x bypass permissions on y", "bypass"), ("bypass permissions on ... accept edits on", "accept edits"),
             ("accept edits on ... bypasspermissionson", "bypass"), ("no indicator", None),
             ("plan mode on", "plan"), ("\u23f5\u23f5 don't ask on (shift+tab to cycle)", "don't ask"),
             ("don\u2019t ask on", "don't ask"), ("  manual mode on \u00b7 ? for shortcuts", "manual"),
             ("auto mode on", "auto"), ("\u276f 1. Yes, and use auto mode\n   2. No", None),
             ("bypass permissions on ... plan mode on (shift+tab to cycle)", "plan"),
             # Prose printed after an indicator never reads as one.
             ("\u23f8 plan mode on (shift+tab to cycle)\nSwitch to auto mode only if needed", "plan"),
             ("\u23f8 plan mode on\nrun it in bypass once, then stop", "plan"),
             ("\u23f8 manual mode on\nthe plan mode one-pager is onto main", "manual"),
             ("\u23f5\u23f5 don't ask on\naccept edits onward", "don't ask")]
    for text, want in modes:
        got = last_mode(text)
        if got != want:
            print(f"FAIL last_mode({text!r}) = {got!r}, want {want!r}")
            failures += 1
    # name_hold: (mode, permissionRequestHook, dial, what the skip names; () = named).
    on, off = dial_verdict({"answered": True, "level": "on"}), dial_verdict({"answered": True, "level": "off"})
    holds = [
        ("bypass", None, (False, "dial UNKNOWN"), ()),  # bypass is named exactly as before
        ("manual", "registered", on, ()), ("accept edits", "registered", on, ()), ("auto", "registered", on, ()),
        ("manual", "absent", on, ("not registered",)),
        ("manual", None, on, ("not registered", "field missing")),  # a runner build without the field
        ("manual", "Registered", on, ("not registered",)),
        ("manual", "registered", off, ("dial not answered on", "'off'")),
        ("manual", "registered", dial_verdict({"answered": False, "level": "on"}), ("dial not answered on",)),
        ("manual", "registered", dial_verdict({"answered": "true", "level": "on"}), ("dial not answered on",)),
        ("manual", "registered", dial_verdict({"level": "on"}), ("dial not answered on",)),
        ("manual", "registered", dial_verdict({"answered": True}), ("dial not answered on",)),
        ("manual", "registered", dial_verdict({"answered": True, "level": "ON"}), ("dial not answered on",)),
        ("manual", "registered", dial_verdict(None), ("dial not answered on",)),
        ("plan", "registered", on, ("plan mode",)),
        ("don't ask", "registered", on, ("don't ask mode",)),
        (None, "registered", on, ("no permission-mode indicator",)),
        (MODE_UNREAD, "registered", on, ("permission mode UNKNOWN",)),
        (MODE_UNREAD, None, (False, "auto-accept dial UNKNOWN (x)"),
         ("permission mode UNKNOWN", "field missing", "dial UNKNOWN")),
    ]
    for mode, hook, dial, want in holds:
        got = name_hold(mode, hook, dial)
        if bool(got) != bool(want) or any(w not in got for w in want):
            print(f"FAIL name_hold({mode!r}, {hook!r}, {dial!r}) = {got!r}, want {want or 'named'}")
            failures += 1
    # The reads behind it, against stubbed runner doors: /health is read at
    # data.permissionAutoAccept, and the terminal row only outside bypass mode.
    import http.client
    real = cfs.read, cfs.raw_tail, cfs.terminals
    paths = []

    def health(body):
        def read(path, key, timeout=60):
            paths.append(path)
            return cfs.load(body, door="GET " + path, source="selftest").require_key(key)[0]
        return read

    def unreachable(*_a, **_k):
        raise urllib.error.URLError("selftest: refused")

    def torn(*_a, **_k):  # not one of cfs.READ_ERRORS
        raise http.client.IncompleteRead(b"{")
    screens = {"t-bypass": "bypass permissions on", "t-manual": "manual\x1b[1m mode on", "t-plan": "plan mode on",
               "t-gone": "manual mode on", "t-blank": "no status line here", "t-old": "manual mode on",
               "t-dark": None}  # raw_tail's answer for a screen it could not read
    rows = [{"id": "t-manual", "permissionRequestHook": "registered"},
            {"id": "t-plan", "permissionRequestHook": "registered"},
            {"id": "t-blank", "permissionRequestHook": "registered"},
            {"id": "t-dark", "permissionRequestHook": "registered"},
            {"id": "t-old"}]  # spawned by a runner build without the field
    reads = [
        (health(b'{"success":true,"data":{"permissionAutoAccept":{"answered":true,"level":"on"}}}'), True, ""),
        (health(b'{"success":true,"data":{"permissionAutoAccept":{"answered":true,"level":"off"}}}'), False,
         "not answered on"),
        (health(b'{"success":true,"data":{"buildId":"x"}}'), False, "a runner build without it"),
        (health(b'{"success":true,"permissionAutoAccept":{"answered":true,"level":"on"},"data":{}}'), False,
         "a runner build without it"),
        (health(b'{"success":true}'), False, "UNKNOWN"),
        (health(b'{"success":true,"data":null}'), False, "UNKNOWN"),
        (health(b'{"success":false,"error":"boom","data":{}}'), False, "UNKNOWN"),
        (health(b"<html>"), False, "UNKNOWN"),
        (unreachable, False, "UNKNOWN"),
        (torn, False, "UNKNOWN"),
    ]
    sessions = [("t-bypass", on, ""), ("t-manual", on, ""), ("t-manual", off, "dial not answered on"),
                ("t-plan", on, "plan mode"), ("t-gone", on, NOT_LISTED),
                ("t-blank", on, "no permission-mode indicator"), ("t-dark", on, "permission mode UNKNOWN"),
                ("t-old", on, "permissionRequestHook field missing")]
    try:
        for stub, want_on, want_why in reads:
            cfs.read = stub
            try:
                got_on, why = auto_accept_dial()
            except Exception as e:
                got_on, why = None, f"raised {e!r}"
            if got_on != want_on or want_why not in why:
                print(f"FAIL auto_accept_dial() = {(got_on, why)!r}, want {want_on} naming {want_why!r}")
                failures += 1
        cfs.raw_tail = lambda tid, chars=30000: screens[tid]
        cfs.terminals = unreachable  # a bypass session never reads its row
        try:
            bypass_named = session_hold("t-bypass", (False, "x")) == ""
        except cfs.READ_ERRORS:
            bypass_named = False
        if not bypass_named:
            print("FAIL session_hold: a bypass session must be named without reading /terminals")
            failures += 1
        cfs.terminals = lambda: rows
        for tid, dial, want in sessions:
            got = session_hold(tid, dial)
            if bool(got) != bool(want) or want not in got:
                print(f"FAIL session_hold({tid!r}) = {got!r}, want {want or 'named'!r}")
                failures += 1
    finally:
        cfs.read, cfs.raw_tail, cfs.terminals = real
    if any(p != "/health" for p in paths):
        print(f"FAIL auto_accept_dial read {sorted(set(paths))}, want only /health")
        failures += 1
    failures += selftest_prepare_hold()
    failures += selftest_name_outcomes()
    failures += selftest_redirect_menu()
    wait_failures, wait_cells = selftest_wait_option()
    failures += wait_failures
    step_failures, steps = selftest_name_sessions()
    failures += step_failures
    close_failures, close_rows, close_argvs, listings = selftest_close_step()
    failures += close_failures
    runner_failures, runner_cells = selftest_runner_closes()
    failures += runner_failures
    watch_failures, watch_cells = watch_selftest()
    failures += watch_failures
    reply_failures, reply_cells = reply_selftest()
    failures += reply_failures
    width_failures, width_cells = width_selftest()
    failures += width_failures
    cases = [
        ("```\n/rename 614,615 headless agent provisioning\n```\nDerived from #614.",
         "614,615 headless agent provisioning"),
        ("/rename `fleet auto-response`", "fleet auto-response"),
        ("no suggestion here", None),
        ("/rename /etc/passwd", None),
        ("/rename <script>", None),
        ("/rename " + "x" * 81, None),
        ("/rename first\n...\n/rename 1917 nudge stopped sessions", "1917 nudge stopped sessions"),
        ("Run `/rename x` yourself", None),
    ]
    menu = ("You've hit your weekly limit\nWhat do you want to do?\n  \u276f1. Stop and wait for limit to reset\n"
            "   2. Resume when the limit resets\n Enter to confirm \u00b7 Esc to cancel")
    # Plan 2026-11-12-a-limit-hit-by-a-background-subagent-shows-only-the-rate-limit-menu-so-the-pane-is-never-migrated,
    # Phase 2: the measured screen, whose menu draws its border after the key hint, reads open; a hint followed
    # by any other text is a menu left in scrollback.
    for text, want in ((menu, True), ("What do you want to do?\n 1. Yes\n 2. No", False),
                       (cfs.LIMIT_MENU_SCREEN, True), (cfs.LIMIT_MENU_SCREEN + "\r\u276f ", False),
                       (menu + "\n\u25cf Resumed.", False),
                       # SYNTHETIC bare-"Stop" menus (layout unmeasured): see cfs.limit_menu_stop_screen.
                       (cfs.limit_menu_stop_screen(), True),
                       (cfs.limit_menu_stop_screen(question="   What do you wan to do?"), True),
                       (cfs.limit_menu_stop_screen(question="   What d you want to do?"), True),
                       (cfs.limit_menu_stop_screen(width=300), True),
                       (cfs.limit_menu_stop_screen(opt1="   \u276f 1. Stop hook"), False),
                       (cfs.limit_menu_stop_screen(question="Another question", rest=()), False),
                       (cfs.limit_menu_stop_screen(opt1="   \u276f 11. Stop"), False),
                       (cfs.limit_menu_stop_screen() + "\r\u276f ", False),
                       (cfs.limit_menu_stop_screen().replace("\u2594", "") + "\n\u25cf Resumed.", False)):
        if limit_menu_open(text) != want:
            print(f"FAIL limit menu({text[-30:]!r}) != {want}")
            failures += 1
    # One reading of the menu: triage's helpers are the screen verdict's own (D2).
    if not all(mine is theirs for mine, theirs in ((LIMIT_MENU, cfs.LIMIT_MENU), (LIMIT_MENU_STOP, cfs.LIMIT_MENU_STOP),
                                                    (MENU_OPEN, cfs.MENU_OPEN),
                                                    (limit_menu_open, cfs.limit_menu_open))):
        print("FAIL the limit-menu helpers are not close-finished-sessions.py's own")
        failures += 1
    for text, want in cases:
        got = suggested_name(text)
        if got != want:
            print(f"FAIL suggested_name({text[:40]!r}) = {got!r}, want {want!r}")
            failures += 1
    pages = {"p1": "infra", "p2": "Infra ", "p3": "web", "p4": "infra-2"}
    tabs = [(["infra"], ({"p1", "p2"}, [])), (["WEB", "infra"], ({"p1", "p2", "p3"}, [])),
            (["inf"], (set(), ["inf"])), (["web", "nope"], ({"p3"}, ["nope"])), ([" web "], ({"p3"}, []))]
    for names, want in tabs:
        got = tab_pages(pages, names)
        if got != want:
            print(f"FAIL tab_pages({names!r}) = {got!r}, want {want!r}")
            failures += 1
    pin_failures, pin = selftest_doc_pin(command_doc_path("triage-sessions.md"))
    failures += pin_failures
    status_failures, status_cells = selftest_layout_status_words()
    failures += status_failures
    pin = f"{pin}, {status_cells} layout-status cells"
    print(f"selftest: {len(cases)} name cases, {len(modes)} mode cases, {len(holds)} hold cases, "
          f"{len(reads)} dial reads, {len(sessions) + 1} session holds, {steps} name-step runs, "
          f"{len(tabs)} tab cases, {close_rows} close-prediction rows, {close_argvs} close-argv parses, "
          f"{runner_cells} runner-decides cells, "
          f"{listings} listing checks (custody x2, held section, nudge x2), {watch_cells} watch cells, {reply_cells} reply/merge cells, {width_cells} prompt-width cells, "
          f"{wait_cells} wait-option cells, {pin}, {failures} failure(s)")
    return 1 if failures else 0


# Every row word runner-layout.py prints for a page (plan
# 2026-11-20-triage-sessions-stop-hook-continuation-reads-as-a-revival, Phase 2), as literals.
LAYOUT_ROW_WORDS = ("SET", "SKIPPED", "DRY-RUN", "FAILED")


def doc_bullet(doc, name):
    """The text of the `- **<name>**:` bullet in a command doc's output section,
    up to the next top-level bullet or blank line; "" when there is none."""
    lines = doc.splitlines()
    for i, line in enumerate(lines):
        if line.startswith(f"- **{name}**:"):
            out = [line]
            for nxt in lines[i + 1:]:
                if not nxt.strip() or nxt.startswith("- "):
                    break
                out.append(nxt)
            return " ".join(x.strip() for x in out)
    return ""


def selftest_doc_pin(path, layout_path=None):
    """(failures, count phrase): /triage-sessions' own doc names every row word
    the layout step can print (LAYOUT_ROW_WORDS) in its layout bullet's row
    list - the first parenthesised list of backticked words, `(`SET`, ...)`,
    not merely somewhere in the bullet's prose - and `SELF` in its close and
    nudge bullets; and LAYOUT_ROW_WORDS is every word runner-layout.py
    (`layout_path`, default: beside this script) assigns. That comparison runs
    first; a doc that cannot be found (a provisioned tree without commands)
    leaves the doc checks UNKNOWN: no failure from them, and no pass."""
    failures, checks = 0, 0
    # The literals must be every row word runner-layout.py itself assigns, so a row word added there turns
    # this pin red rather than going unlisted. A MISSING runner-layout.py is UNKNOWN for this one check
    # only; one that is present but cannot be followed FAILs (below). It runs first, so a missing doc does
    # not switch it off.
    if layout_path is None:
        layout_path = os.path.join(_here, "runner-layout.py")
    printed, why = layout_status_words(layout_path)
    unknown = ""
    if printed is None and os.path.isfile(layout_path):
        # runner-layout.py ships beside this script in both trees, so a file that is THERE but cannot be
        # followed means its shape changed: a failure, never a comparison quietly switched off.
        checks += 1
        print(f"FAIL the layout row words could not be read from {why} - an unreadable file (fix its "
              "permissions or encoding) or a form layout_status_words must be taught")
        failures += 1
    elif printed is None:
        print(f"doc pin UNKNOWN: {why}")
        unknown = f" (runner-layout.py comparison UNKNOWN: {why})"
    else:
        checks += 1
        if printed != set(LAYOUT_ROW_WORDS):
            print(f"FAIL LAYOUT_ROW_WORDS {sorted(LAYOUT_ROW_WORDS)} != the status words runner-layout.py assigns "
                  f"{sorted(printed)}")
            failures += 1
    if path is None:
        print("doc pin UNKNOWN: .claude/commands/triage-sessions.md not found beside this script")
        return failures, f"{checks} doc-pin checks, doc UNKNOWN (no doc){unknown}"
    try:
        with open(path, encoding="utf-8") as fh:
            doc = fh.read()
    except (OSError, ValueError) as exc:  # ValueError: a non-UTF-8 file
        print(f"doc pin UNKNOWN: {path}: {exc}")
        return failures, f"{checks} doc-pin checks, doc UNKNOWN (unreadable){unknown}"
    rows = re.search(r"\((`[A-Z-]+`(?:, `[A-Z-]+`)*)\)", doc_bullet(doc, "layout"))
    listed = set(re.findall(r"`([A-Z-]+)`", rows.group(1))) if rows else set()
    for word in LAYOUT_ROW_WORDS:
        checks += 1
        if word not in listed:
            print(f"FAIL triage-sessions.md's layout bullet row list never names `{word}`, a row runner-layout.py "
                  "prints")
            failures += 1
    for step in ("close", "nudge"):
        checks += 1
        if "`SELF` (the terminal running this command)" not in doc_bullet(doc, step):
            print(f"FAIL triage-sessions.md's {step} bullet never names `SELF` (the terminal running this command)")
            failures += 1
    return failures, f"{checks} doc-pin checks{unknown}"


def layout_status_words(path):
    """(words, why): every string literal runner-layout.py assigns to a row's
    `status` - a `row["status"]` target (alone, annotated or in a tuple
    assignment, its value a literal or a conditional of literals), a `"status"`
    key in a dict literal, or a `status=` keyword (`dict(...)`,
    `row.update(...)`); an augmented `row["status"] +=` is non-literal. Read
    through `ast`, so a value on a continuation line counts. A status assigned
    from anything but a literal, a `"status"` string used any other way (a
    `setdefault("status", ...)` argument, a variable key), or a file that
    cannot be read or parsed, is (None, why): UNKNOWN, never a set to compare."""
    import ast
    try:
        with open(path, encoding="utf-8") as fh:
            tree = ast.parse(fh.read(), path)
    except (OSError, SyntaxError, ValueError) as exc:  # ValueError: non-UTF-8, or a null byte
        return None, f"{path}: {exc}"
    words, opaque = set(), []

    def take(value):
        if isinstance(value, ast.Constant) and isinstance(value.value, str):
            words.add(value.value)
        elif isinstance(value, ast.IfExp):
            take(value.body)
            take(value.orelse)
        else:
            opaque.append(f"line {value.lineno}")

    def is_status(t):
        return (isinstance(t, ast.Subscript) and isinstance(t.slice, ast.Constant)
                and t.slice.value == "status")

    # Every "status" string is a subscript key (a write is read below, a read is harmless), a dict-literal
    # key, or the key of a `.get(...)` read; any other use is a write this reader cannot follow.
    accounted = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Subscript) and isinstance(node.slice, ast.Constant):
            accounted.add(id(node.slice))
        elif isinstance(node, ast.Dict):
            accounted.update(id(k) for k in node.keys if k is not None)
        elif (isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute) and node.func.attr == "get"
              and node.args):
            accounted.add(id(node.args[0]))  # row.get("status") is a read
    for node in ast.walk(tree):
        if isinstance(node, ast.Constant) and node.value == "status" and id(node) not in accounted:
            opaque.append(f"line {node.lineno}")
    handled = set()  # the status-write targets the arms below read
    for node in ast.walk(tree):
        if isinstance(node, ast.Assign):
            for target in node.targets:
                if is_status(target):
                    handled.add(id(target))
                    take(node.value)
                elif (isinstance(target, ast.Tuple) and isinstance(node.value, ast.Tuple)
                      and len(target.elts) == len(node.value.elts)
                      and not any(isinstance(x, ast.Starred) for x in target.elts + node.value.elts)):
                    # pairs by position only when nothing is starred and the lengths agree; any other
                    # tuple shape is left to the unhandled-Store catch-all below (UNKNOWN)
                    for t, v in zip(target.elts, node.value.elts):
                        if is_status(t):
                            handled.add(id(t))
                            take(v)
        elif isinstance(node, ast.AnnAssign) and is_status(node.target):
            handled.add(id(node.target))
            if node.value is not None:
                take(node.value)
        elif isinstance(node, ast.keyword) and node.arg == "status":  # dict(status=...), row.update(status=...)
            take(node.value)
        elif isinstance(node, ast.Dict):
            for k, v in zip(node.keys, node.values):
                if isinstance(k, ast.Constant) and k.value == "status":
                    take(v)
    # A status write in any other target shape (an augmented `+=`, a list target, a nested tuple, a for/with
    # target) is one the arms above did not read: UNKNOWN, never a word silently left out.
    opaque += [f"line {n.lineno}" for n in ast.walk(tree)
               if is_status(n) and isinstance(n.ctx, ast.Store) and id(n) not in handled]
    if opaque:
        return None, f"{path}: a status used in a form this reader cannot follow ({', '.join(opaque)})"
    return words, ""


def selftest_layout_status_words():
    """(failures, cells): layout_status_words on synthetic sources, one cell per
    assignment form, so each UNKNOWN arm and each literal arm can fail."""
    import tempfile
    cells = [
        ('r["status"] = "A"\n', {"A"}),
        ('r["status"], r["why"] = ("B", x)\nr["status"] = "C" if c else "D"\n', {"B", "C", "D"}),
        ('r["status"]: str = "W"\n', {"W"}),
        ('r = dict(status="Q")\nr.update(status="R")\n', {"Q", "R"}),
        ('r = {"status": "Z"}\nif r["status"] == "Z":\n    pass\n', {"Z"}),
        ('r["status"] += "x"\n', None),
        ('r["status"], y = f()\n', None),
        ('r["status"] = g()\n', None),
        ('r["status"] = "A" if c else s\n', None),
        ('r.setdefault("status", "P")\n', None),
        ('if r.get("status") == "A":\n    pass\nr["status"] = "A"\n', {"A"}),
        ('k = "status"\nr[k] = "J"\n', None),
        ('*a, r["status"] = "A", "B", "C"\n', None),
        ('r["status"] = (\n', None),
        ('[r["status"], y] = "A", x\n', None),
        ('(r["status"], a), b = ("A", 1), 2\n', None),
        ('for r["status"] in ("A",):\n    pass\n', None),
    ]
    failures = 0
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "layout.py")
        for k, (src, want) in enumerate(cells):
            with open(path, "w", encoding="utf-8") as fh:
                fh.write(src)
            got, _why = layout_status_words(path)
            if got != want:
                print(f"FAIL layout_status_words cell {k} ({src.strip()[:40]!r}) = {got!r}, want {want!r}")
                failures += 1
        # A file that is not UTF-8 is UNKNOWN, never a crash out of the selftest.
        with open(path, "wb") as fh:
            fh.write(b'r["status"] = "\xff"\n')
        cells.append(("non-UTF-8", None))
        got, _why = layout_status_words(path)
        if got is not None:
            print(f"FAIL layout_status_words on a non-UTF-8 file = {got!r}, want None")
            failures += 1
        # The doc pin's two drift detectors, driven on a synthetic runner-layout.py beside the real doc: an
        # extra row word, and a file that is present but cannot be followed, each fail the pin exactly once.
        # A minimal conforming doc, so these cells test only the detectors: a defect in the real doc is the
        # doc pin's own failure, never blamed on a drift cell.
        doc = os.path.join(d, "triage-sessions.md")
        with open(doc, "w", encoding="utf-8") as fh:
            fh.write("- **close**: `SELF` (the terminal running this command)\n"
                     "- **layout**: (`SET`, `SKIPPED`, `DRY-RUN`, `FAILED`)\n"
                     "- **nudge**: `SELF` (the terminal running this command)\n")
        drift = [('r["status"] = "SET"\nr["status"] = "SKIPPED"\nr["status"] = "DRY-RUN"\n'
                  'r["status"] = "FAILED"\n', 0),
                 ('r["status"] = "SET"\nr["status"] = "SKIPPED"\nr["status"] = "DRY-RUN"\n'
                  'r["status"] = "FAILED"\nr["status"] = "PARKED"\n', 1),
                 ('r["status"] = (\n', 1)]
        import contextlib
        import io
        for k, (src, want) in enumerate(drift):
            with open(path, "w", encoding="utf-8") as fh:
                fh.write(src)
            with contextlib.redirect_stdout(io.StringIO()):
                got, _phrase = selftest_doc_pin(doc, path)
            cells.append((src, want))
            if got != want:
                print(f"FAIL selftest_doc_pin drift cell {k}: {got} failure(s), want {want}")
                failures += 1
    return failures, len(cells)


def selftest_name_sessions():
    """Drive name_sessions() itself against stubbed runner doors. The
    ready_to_type stub records each row that reaches it and refuses it, and
    submit raises, so no run can type into a pane; cfs.API points at a closed
    port as a backstop. Returns (failures, runs)."""
    import contextlib
    import http.client
    import io
    failures = 0
    g = globals()
    saved = cfs.API, cfs.read, cfs.raw_tail, cfs.terminals, g["ready_to_type"], g["submit"]
    screens = {"t-bypass": "\u23f5\u23f5 bypass permissions on (shift+tab to cycle)",
               "t-manual": "\u23f8 manual\x1b[1m mode on",  # the ANSI strip must run before the match
               "t-old": "\u23f8 manual mode on", "t-plan": "\u23f8 plan mode on", "t-gone": "\u23f8 manual mode on",
               "t-blank": "no status line here", "t-dark": None}  # None: raw_tail could not read the screen
    rows = [{"id": "t-manual", "permissionRequestHook": "registered"}, {"id": "t-old"},
            {"id": "t-plan", "permissionRequestHook": "registered"},
            {"id": "t-blank", "permissionRequestHook": "registered"},
            {"id": "t-dark", "permissionRequestHook": "registered"}]  # no t-bypass row: bypass never reads one
    on = b'{"success":true,"data":{"permissionAutoAccept":{"answered":true,"level":"on"}}}'
    off = b'{"success":true,"data":{"permissionAutoAccept":{"answered":true,"level":"off"}}}'

    def torn(*_a, **_k):  # not one of cfs.READ_ERRORS
        raise http.client.IncompleteRead(b"{")
    # (case, /health body or None to raise, /terminals, targets, rows that reach ready_to_type,
    #  {tid: what its SKIPPED line names}, /health reads, whether the re-screen raises)
    runs = [
        ("dial on", on, lambda: rows, ["t-bypass", "t-manual", "t-old", "t-plan", "t-blank", "t-dark", "t-gone"],
         {"t-bypass", "t-manual"},
         {"t-old": "permissionRequestHook field missing", "t-plan": "plan mode",
          "t-blank": "no permission-mode indicator", "t-dark": "permission mode UNKNOWN",
          "t-gone": "- " + NOT_LISTED}, 1, False),  # not listed: no permission-dialog prefix
        ("dial off", off, lambda: rows, ["t-bypass", "t-manual"], {"t-bypass"},
         {"t-manual": "dial not answered on"}, 1, False),
        ("/terminals fails", on, torn, ["t-bypass", "t-manual"], {"t-bypass"}, {"t-manual": "UNKNOWN"}, 1, False),
        ("/health fails", None, lambda: rows, ["t-manual", "t-old"], set(),
         {"t-manual": "dial UNKNOWN", "t-old": "permissionRequestHook field missing"}, 1, False),
        ("re-screen fails", on, lambda: rows, ["t-bypass"], {"t-bypass"},
         {"t-bypass": "UNKNOWN at re-screen, not sent"}, 1, True),
        ("no targets", on, lambda: rows, [], set(), {}, 0, False),
    ]
    try:
        cfs.API = "http://127.0.0.1:9"
        cfs.raw_tail = lambda tid, chars=30000: screens[tid]
        for case, body, terms, tids, want_reached, want_skips, want_reads, ready_raises in runs:
            reached, paths = [], []

            def read(path, key, timeout=60, body=body):
                paths.append(path)
                if body is None:
                    raise http.client.IncompleteRead(b"{")
                return cfs.load(body, door="GET " + path, source="selftest").require_key(key)[0]

            def ready(tid, *_a, reached=reached, raises=ready_raises, **_k):
                reached.append(tid)
                if raises:  # not one of cfs.READ_ERRORS
                    raise http.client.IncompleteRead(b"{")
                return False, "selftest stub", None

            def typed(tid, message):
                raise AssertionError(f"name_sessions tried to type {message!r} into {tid}")
            cfs.read, cfs.terminals, g["ready_to_type"], g["submit"] = read, terms, ready, typed
            out = io.StringIO()
            a = argparse.Namespace(idle_min=15, cooldown_hours=None, name_timeout=0)
            try:
                with contextlib.redirect_stdout(out):
                    name_sessions([{"terminalId": t, "name": t} for t in tids], a, "")
            except Exception as e:
                print(f"FAIL name_sessions [{case}] raised {e!r}")
                failures += 1
                continue
            lines = out.getvalue().splitlines()
            # The report path applies the same hold: it would name exactly the
            # rows a run lets through to ready_to_type, and says why for the rest.
            run_paths, paths[:] = list(paths), []
            rep = io.StringIO()
            try:
                with contextlib.redirect_stdout(rep):
                    name_report([{"terminalId": t, "name": t, "tab": "tab"} for t in tids])
            except Exception as e:
                print(f"FAIL name_report [{case}] raised {e!r}")
                failures += 1
                continue
            rlines = rep.getvalue().splitlines()
            would = {t for t in tids if any(f"would name {t[:8]}" in ln for ln in rlines)}
            if would != (want_reached if not ready_raises else set(tids)):
                print(f"FAIL name_report [{case}] would name {sorted(would)}, want {sorted(want_reached)}: {rlines}")
                failures += 1
            if not ready_raises:  # a re-screen failure is not a hold, so the report cannot name it
                for tid, why in want_skips.items():
                    if not any(f"would skip {tid[:8]}" in ln and why in ln for ln in rlines):
                        print(f"FAIL name_report [{case}] printed no 'would skip' {tid} naming {why!r}: {rlines}")
                        failures += 1
            if len(paths) != want_reads or any(p != "/health" for p in paths):
                print(f"FAIL name_report [{case}] read {paths}, want /health {want_reads} time(s)")
                failures += 1
            if set(reached) != want_reached:
                print(f"FAIL name_sessions [{case}] reached ready_to_type for {sorted(reached)}, "
                      f"want {sorted(want_reached)}")
                failures += 1
            for tid, why in want_skips.items():
                if not any(f"SKIPPED {tid[:8]}" in ln and why in ln for ln in lines):
                    print(f"FAIL name_sessions [{case}] printed no SKIPPED {tid} naming {why!r}: {lines}")
                    failures += 1
            if len(run_paths) != want_reads or any(p != "/health" for p in run_paths):
                print(f"FAIL name_sessions [{case}] read {run_paths}, want /health {want_reads} time(s)")
                failures += 1
    finally:
        cfs.API, cfs.read, cfs.raw_tail, cfs.terminals, g["ready_to_type"], g["submit"] = saved
    return failures, len(runs)


def selftest_close_step():
    """The close step against close-finished-sessions.py itself (plan Phase 2,
    N2 and D2). Its report names exactly the rows that script's --close would
    close - each row's close-screen verdict in cfs.CLOSABLE - and none of them is
    a row coord does not read finished (a closeout phrase, a nothing-owed footer,
    a runner mark beside waiting_human, working or no status). Its acting header
    names the screen-time count, and the argv it runs the helper with parses with
    that script's own parser, for every option this script takes. The verdicts
    come from cfs.classify over stubbed reads (no runner, no process table), and
    main() runs with every door stubbed and nothing able to close or type.
    The close step names each CUSTODY row for the operator in both modes, and
    the nudge step's listing names a contradicted finish as nudged, and STUCK
    for the operator. Returns (failures, rows, argv parses, listing checks)."""
    import contextlib
    import io
    failures = 0
    g = globals()
    now = time.time() * 1000
    m = 60000
    idle = {"final_text": "Fixed the bug and pushed it.", "final_text_at": now - 60 * m,
            "last_prompt": now - 62 * m, "last_prompt_text": "fix the bug", "last_asst": now - 60 * m,
            "last_activity": now - 60 * m, "pending_tool": False, "last_turn_open": now - 62 * m,
            "last_turn_open_text": "fix the bug", "task_prompts": 1, "cwd": cfs.LINKED_CWD}
    shut = dict(idle, final_text="PR #3 landed.\n\nSAFE TO CLOSE")
    footer = dict(idle, final_text="Done.\n\n**POLICY_COMPLIANCE**\n- **Final state:** this session owes nothing.")
    mark = {"finished": True, "finishedAt": int(now - 61 * m)}
    by_time = {"sessionStatus": "finished", "sessionStatusSince": int(now - 61 * m)}
    table = [  # (terminal id, claude alive, registry row, readiness row, transcript, closable under the policy)
        ("c0000001", True, {}, by_time, idle, True),
        ("c0000002", True, mark, {"sessionStatus": "finished"}, idle, True),
        ("c0000003", False, mark, {}, idle, True),  # claude has exited: EXITED-FINISHED
        ("c0000004", True, {}, {"sessionStatus": "working"}, shut, False),
        ("c0000005", True, {}, {"sessionStatus": "waiting_human"}, shut, False),
        ("c0000006", True, {}, {}, footer, False),
        ("c0000007", True, mark, {"sessionStatus": "waiting_human"}, idle, False),
        ("c0000008", True, mark, {"sessionStatus": "working"}, idle, False),
        ("c0000009", True, mark, {}, idle, False),
        ("c0000010", True, {}, by_time, dict(idle, cwd="/w/repo"), False),  # a primary checkout: CUSTODY
        # a turn inside coord's 1 s stamp band: close keeps it, nudge holds it (finish_stranded.in_band)
        ("c0000011", True, {}, {"sessionStatus": "finished", "sessionStatusSince": int(now - 62 * m) + 500}, idle,
         False),
    ]
    txs = {f"s-{tid}": tx for tid, _, _, _, tx, _ in table}
    stubs = {"proc_facts": lambda tbl, pid, windows=None: ([11], [], []),
             "live_session_ids": lambda claudes: set(txs), "raw_tail": lambda tid, chars=30000: "screen",
             "running_evidence": lambda text: None, "prompt_state": lambda raw, *, cols: ("empty", ""),
             "transcript_facts": lambda row: dict(txs[row["claudeSessionId"]]),
             "git_rev_parse_dirs": cfs.fake_git_dirs}  # the custody probe: no git runs
    saved_cfs = {k: getattr(cfs, k) for k in list(stubs) + ["terminals", "open_rows", "prepare_status", "API"]}
    saved_g = {k: g[k] for k in ("PASS", "run_helper")}
    saved_screen, saved_argv = nss.screen, sys.argv

    class Recorder:
        def __getattr__(self, _name):
            return lambda *a, **k: []
    res = []
    try:
        for k, v in stubs.items():
            setattr(cfs, k, v)
        ready = {f"s-{tid}": rp for tid, _, _, rp, _, _ in table}
        for tid, alive, row, rp, tx, _ in table:
            reg = dict(row, claudeSessionId=f"s-{tid}")
            term = {"id": tid, "isAlive": alive, "pid": 10 if alive else 99}
            verdict, why = cfs.classify(term, reg, {10: (1, ["bash"])}, 15, "", ready)
            code, why = cfs.coded_row(why, None)  # as cfs.screen_all lifts it
            judged, reasons = nss.judge(verdict, why, nss.row_facts(reg, ready), tx, now, None)
            res.append({"terminalId": tid, "verdict": judged, "screen": verdict, "reasons": reasons, "name": tid,
                        "tab": "t", "account": "a", "claudeSessionId": f"s-{tid}", "reason_code": code})
        policy = {tid for tid, _, _, _, _, ok in table if ok}
        closer = {r["terminalId"] for r in res if r["screen"] in cfs.CLOSABLE}  # what --close targets
        if closer != policy:
            print(f"FAIL close screen: --close would target {sorted(closer)}; only {sorted(policy)} are finished in "
                  f"coord (or exited): {[(r['terminalId'], r['screen']) for r in res]}")
            failures += 1
        g["PASS"], cfs.terminals, cfs.open_rows = Recorder(), lambda: [], lambda: {}
        cfs.prepare_status = lambda: ("clear", "")
        nss.screen = lambda *a, **k: ([dict(r) for r in res], [], None)
        out = io.StringIO()
        sys.argv = ["triage-sessions.py", "--skip", "limit,name,layout,nudge"]
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
            main()
        said = [ln.split() for ln in out.getvalue().splitlines() if ln.strip().startswith("would close ")]
        named = {w[2] for w in said}
        if named != closer or any(w[-1] != f"({next(r['screen'] for r in res if r['terminalId'] == w[2])})"
                                  for w in said):
            print(f"FAIL close report: would close {sorted(named)}, the closer's own screen closes {sorted(closer)}: "
                  f"{out.getvalue()!r}")
            failures += 1
        # A CUSTODY row (c0000010, a primary checkout) is named for the operator in both modes: no step
        # closes or nudges it.
        custody = {r["terminalId"] for r in res if r["screen"] == "CUSTODY"}

        def custody_listed(text):
            return {ln.split()[1] for ln in text.splitlines() if ln.strip().startswith("CUSTODY ")
                    and "custody: not a linked worktree" in ln and ln.rstrip().endswith("; for the operator")}
        if custody != {"c0000010"} or custody_listed(out.getvalue()) != custody:
            print(f"FAIL close report: CUSTODY rows {sorted(custody)}, named for the operator "
                  f"{sorted(custody_listed(out.getvalue()))}: {out.getvalue()!r}")
            failures += 1
        # Plan 2026-11-07-triage-sessions-ten-gaps-from-an-every-page-act-run Phase 2: after == close, the
        # finished rows a screen rule holds, each with its finish_stranded code; no uncoded row.
        coded = {r["terminalId"]: r["reason_code"] for r in res if r.get("reason_code")}
        want_coded = {"c0000007": "finish_stranded.coord_status", "c0000008": "finish_stranded.coord_status",
                      "c0000011": "finish_stranded.in_band"}
        held = out.getvalue().split(f"== FINISHED, HELD BY A SCREEN RULE (not closed): {len(want_coded)}\n", 1)
        shown = {ln.split()[0]: ln for ln in (held[1].splitlines() if len(held) == 2 else []) if ln.startswith("  c")}
        if coded != want_coded or set(shown) != set(want_coded) or not all(
                f"] {code}: " in held[1] for code in want_coded.values()):
            print(f"FAIL close report: the held section lists {sorted(shown)}, coded {coded}; want {want_coded}: "
                  f"{out.getvalue()!r}")
            failures += 1
        # Acting: the header names the screen-time count, and the helper's argv is one it accepts.
        ran = []
        g["run_helper"] = lambda script, args: ran.append((script, list(args))) or (0, "")
        out = io.StringIO()
        sys.argv = ["triage-sessions.py", "--act", "--skip", "limit,name,layout,nudge", "--only", "c0", "--port",
                    "9877", "--idle-min", "7"]
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
            main()
        if f"== close ({len(closer)} closable at screen time; close-finished-sessions.py re-screens each row " \
                "before its DELETE)" not in out.getvalue() or [s for s, _ in ran] != ["close-finished-sessions.py"]:
            print(f"FAIL close --act: header or helper run wrong: {out.getvalue()!r} {ran}")
            failures += 1
        if custody_listed(out.getvalue()) != custody:
            print(f"FAIL close --act: CUSTODY rows {sorted(custody)}, named for the operator "
                  f"{sorted(custody_listed(out.getvalue()))}: {out.getvalue()!r}")
            failures += 1
        # Every option this script takes, set at once, still builds an argv the helper's parser accepts.
        ap = build_parser()
        every = []
        for act in ap._actions:
            flag = next((o for o in act.option_strings if o.startswith("--")), None)
            if flag and flag != "--help":
                every += [flag] if act.nargs == 0 else [flag, "1" if act.type in (int, float) else "x"]
        argvs = [args for _, args in ran] + [close_argv(ap.parse_args(every), ["--rows-out", "rows.jsonl"])]
        for args in argvs:
            try:
                with contextlib.redirect_stderr(io.StringIO()):
                    cfs.build_parser().parse_args(args)
            except SystemExit:
                print(f"FAIL close step argv {args} is refused by close-finished-sessions.py's own parser")
                failures += 1
        # The nudge step's listing (plan Phase 6): a finish the session's own record contradicts is listed
        # as nudged, so /next-move reconciles it; only STUCK is left for the operator.
        stuck = {"terminalId": "c0000099", "verdict": "STUCK", "screen": "ACTIVE", "name": "stuck", "tab": "t",
                 "account": "a", "reasons": ["3 /next-move nudges in a row made no progress"]}
        nss.screen = lambda *a, **k: ([dict(r) for r in res] + [dict(stuck)], [], None)
        out = io.StringIO()
        sys.argv = ["triage-sessions.py", "--skip", "close,limit,name,layout"]
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
            main()
        lines = [ln.split() for ln in out.getvalue().splitlines()]
        contradicted = {r["terminalId"] for r in res if r["screen"] == "CONTRADICTED" and r["verdict"] == "STOPPED"}
        listed = {w[1] for w in lines if w[:1] == ["CONTRADICTED"] and "nudged:" in w}
        nudged = {w[2] for w in lines if w[:2] == ["would", "nudge"]}
        if not contradicted or listed != contradicted or not contradicted <= nudged or \
                not any(w[:2] == ["STUCK", "c0000099"] for w in lines) or "c0000099" in nudged:
            print(f"FAIL nudge listing: contradicted {sorted(contradicted)}, listed as nudged {sorted(listed)}, "
                  f"would nudge {sorted(nudged)}: {out.getvalue()!r}")
            failures += 1
        # Phase 2: a HELD row carrying a finish_stranded code is listed for the operator, with its code, and
        # never nudged; an uncoded HELD row is not listed.
        held_coded = {r["terminalId"] for r in res if r["verdict"] == "HELD" and r.get("reason_code")}
        listed_held = {w[1] for w in lines if w[:1] == ["HELD"] and any(x.startswith("finish_stranded.") for x in w)}
        uncoded_held = {r["terminalId"] for r in res if r["verdict"] == "HELD" and not r.get("reason_code")}
        if held_coded != {"c0000007", "c0000011"} or listed_held != held_coded or held_coded & nudged \
                or any(w[:1] == ["HELD"] and w[1] in uncoded_held for w in lines):
            print(f"FAIL nudge listing: coded HELD {sorted(held_coded)}, listed {sorted(listed_held)}, uncoded HELD "
                  f"{sorted(uncoded_held)}: {out.getvalue()!r}")
            failures += 1
    finally:
        sys.argv = saved_argv
        nss.screen = saved_screen
        g.update(saved_g)
        for k, v in saved_cfs.items():
            setattr(cfs, k, v)
    failures += layout_step_selftest(res)
    return failures, len(table), len(argvs), 5


def selftest_runner_closes():
    """The close step by who decides, through main() with every door stubbed:
    which helper runs and with what, that this script's own close step (its rule
    and its would-close prediction) then stays out, and what the helper's exit
    code does to the pass. (failures, cells)"""
    import contextlib
    import io
    g = globals()
    rc = nss.runner_closing
    spec = importlib.util.spec_from_file_location("runner_closing_cli", os.path.join(_here, "runner-closing.py"))
    helper = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(helper)
    row = {"terminalId": "f1", "verdict": "FINISHED", "screen": "FINISHED", "tab": "t", "name": "n", "reasons": []}
    saved_g = {k: g[k] for k in ("PASS", "run_helper")}
    saved_cfs = {k: getattr(cfs, k) for k in ("terminals", "open_rows", "prepare_status", "API")}
    saved_nss = {k: getattr(nss, k) for k in ("screen", "runner_list")}
    saved_argv = sys.argv

    class Recorder:
        def rows_out(self, _step):
            return ["--rows-out", "r"]

        def __getattr__(self, _name):
            return lambda *a, **k: None
    cells = [  # who answers, the flags, the helper's exit code -> the close helper, its argv, the pass's exit code
        (rc.ANSWERED, ["--act", "--only", "f", "--port", "9"], 0, "runner-closing.py",
         ["--close", "--rows-out", "r", "--only", "f", "--port", "9"], 0),
        (rc.ANSWERED, [], 0, "runner-closing.py", [], 0),
        (rc.ANSWERED, ["--act"], 1, "runner-closing.py", ["--close", "--rows-out", "r"], 1),
        (rc.ANSWERED, ["--act", "--only", "f"], 5, "runner-closing.py",
         ["--close", "--rows-out", "r", "--only", "f"], 0),
        (rc.UNREAD, ["--act"], 3, "runner-closing.py", ["--close", "--rows-out", "r"], 1),
        (rc.OLDER, ["--act"], 0, "close-finished-sessions.py", ["--close", "--idle-min", "15", "--rows-out", "r"], 0),
        (rc.ANSWERED, ["--act", "--skip", "close,limit,name,nudge"], 0, None, None, 0),
    ]
    failures = 0
    try:
        g["PASS"], cfs.terminals, cfs.open_rows = Recorder(), lambda: [{"id": "f1", "pageId": "p"}], lambda: {}
        cfs.prepare_status = lambda: ("clear", "")
        nss.screen = lambda *a, **k: ([dict(row)], [], None)
        for state, flags, code, want_script, want_argv, want_exit in cells:
            nss.runner_list = lambda state=state: rc.Answer(state)
            ran = {}

            def run(script, args, ran=ran, code=code):
                ran[script] = list(args)
                return (0 if script == "runner-layout.py" else code), ""
            g["run_helper"] = run
            sys.argv = ["triage-sessions.py", "--skip", "limit,name,nudge", *flags]
            with contextlib.redirect_stdout(io.StringIO()) as out:
                got_exit = main()
            layout = ran.pop("runner-layout.py", None)
            want = {want_script: want_argv} if want_script else {}
            if ran != want or got_exit != want_exit or layout is None or \
                    (want_script != "close-finished-sessions.py" and "--assume-closed" in layout):
                print(f"FAIL close step on a runner that is {state} under {flags}: ran {ran}, layout {layout}, exit "
                      f"{got_exit}; want {want}, exit {want_exit}: {out.getvalue()!r}")
                failures += 1
            if want_script == "runner-closing.py":
                helper.build_parser().parse_args(want_argv)  # exits on a flag that the helper does not take
    finally:
        sys.argv = saved_argv
        g.update(saved_g)
        for mod, saved in ((cfs, saved_cfs), (nss, saved_nss)):
            for k, v in saved.items():
                setattr(mod, k, v)
    return failures, len(cells)


def layout_step_selftest(res):
    """Plan 2026-11-07-triage-sessions-ten-gaps-from-an-every-page-act-run
    Phase 7: the layout step's argv, through main() with every door stubbed. In
    report mode it carries the close step's would-close terminals as
    --assume-closed; with --skip close, and in an act pass, it carries none; and
    --assume-closed only ever rides a --dry-run, which runner-layout.py requires.
    Returns failures."""
    import contextlib
    import io
    failures = 0
    g = globals()
    closer = [r["terminalId"] for r in res if r["screen"] in cfs.CLOSABLE]
    saved_g = {k: g[k] for k in ("PASS", "run_helper")}
    saved_cfs = {k: getattr(cfs, k) for k in ("terminals", "open_rows", "prepare_status", "API")}
    saved_screen, saved_argv = nss.screen, sys.argv

    class Recorder:
        def __getattr__(self, _name):
            return lambda *a, **k: []
    try:
        g["PASS"], cfs.terminals, cfs.open_rows = Recorder(), lambda: [], lambda: {}
        cfs.prepare_status = lambda: ("clear", "")
        cfs.API = "http://127.0.0.1:9"
        for argv, want, err in ((["--skip", "limit,name,nudge"], closer, None),  # report mode, close step on
                                (["--skip", "close,limit,name,nudge"], [], None),  # close skipped: nothing closes
                                (["--act", "--skip", "limit,name,nudge"], [], None),  # act: its closes already ran
                                # readiness unreadable: the closer refuses --close, so nothing would close
                                (["--skip", "limit,name,nudge"], [], "GET /restart-readiness: timed out")):
            nss.screen = lambda *a, err=err, **k: ([dict(r) for r in res], [], err)
            ran = []
            g["run_helper"] = lambda script, args: ran.append((script, list(args))) or (0, "")
            sys.argv = ["triage-sessions.py"] + argv
            out = io.StringIO()
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
                main()
            layout = [args for script, args in ran if script == "runner-layout.py"]
            got = []
            if layout and "--assume-closed" in layout[0]:
                got = layout[0][layout[0].index("--assume-closed") + 1].split(",")
            if not closer or len(layout) != 1 or sorted(got) != sorted(want) \
                    or ("--assume-closed" in layout[0] and "--dry-run" not in layout[0]):
                print(f"FAIL layout step argv under {argv} (readiness error {err!r}): {layout}; "
                      f"want --assume-closed {sorted(want)}")
                failures += 1
            text = out.getvalue()
            if err and ("== close (0 closable)" not in text or CLOSE_REFUSED_UNREADABLE not in text
                        or "would close " in text):
                print(f"FAIL close report with readiness unreadable: {text!r}")
                failures += 1
    finally:
        sys.argv = saved_argv
        nss.screen = saved_screen
        g.update(saved_g)
        for k, v in saved_cfs.items():
            setattr(cfs, k, v)
    return failures


class FakeClock:
    """time.time() and time.sleep() for the watch selftest: a sleep moves the
    clock instead of waiting, so a 60 s watch deadline passes in no real time."""

    def __init__(self, now=1_800_000_000.0):
        self.now = now

    def time(self):
        return self.now

    def sleep(self, seconds):
        self.now += seconds


WATCH_LABELS = ("HANDED", "WAITING", "SENT?", "GONE", "FAILED", "REDIRECT", "WORKING", "PENDING")


def watch_rows(text):
    """{8-character pane id: [watch row labels, in order]} in printed output."""
    rows = {}
    for line in text.splitlines():
        parts = line.split()
        if len(parts) >= 2 and parts[0] in WATCH_LABELS:
            rows.setdefault(parts[1], []).append(parts[0])
    return rows


def watch_selftest():
    """The watch after a limit or nudge send, driven through main() --act, and
    the name step's poll, driven through name_sessions(). Every runner door is
    stubbed, cfs.API points at a closed port as a backstop, and the clock is
    fake, so nothing reaches a runner and no real time passes. Returns
    (failures, cells)."""
    import contextlib
    import http.client
    import io
    g = globals()
    bad = []
    real_aftercare = aftercare
    keys_g = ("PASS", "run_helper", "submit", "write_keys", "post_keys", "ready_to_type", "custom_title", "aftercare",
              "time", "hold_line", "auto_accept_dial", "account_headroom")
    keys_cfs = ("API", "terminals", "open_rows", "raw_tail", "prepare_status", "readiness", "transcript_facts",
                "output_moving", "prompt_state", "read", "page_names", "classify", "proc_table")
    saved_g = {k: g[k] for k in keys_g}
    saved_cfs = {k: getattr(cfs, k) for k in keys_cfs}
    saved_screen, saved_argv = nss.screen, sys.argv
    tmp = tempfile.mkdtemp(prefix="triage-watch-")
    working, idle = "\u273b Working\u2026 (esc to interrupt)", "\u276f "
    unknown = "\u276f /next-move\n  " + UNKNOWN_NEXT_MOVE + "\n"
    outcome_of = {"NUDGED": "done", "SENT?": "sent_unconfirmed", "SKIPPED": "skipped"}
    clock = FakeClock()

    class Rec:
        """PASS for these runs: real --rows-out paths, the limit step's outcomes kept, nothing recorded."""

        def __init__(self):
            self.dir, self.n, self.limit = tempfile.mkdtemp(dir=tmp), 0, None

        def rows_out(self, step):
            self.n += 1
            return ["--rows-out", os.path.join(self.dir, f"{self.n}-{step}.jsonl")]

        def handed_off(self, _targets, outcomes):
            self.limit = dict(outcomes)

        def __getattr__(self, _name):
            return lambda *a, **k: None

    def screen_rows(verdict, panes):
        return [{"terminalId": t, "verdict": verdict, "tab": "tab", "name": t, "reasons": [], "account": "acct",
                 "claudeSessionId": sid} for t, sid in panes]

    def act(step, res, listed, registry, screens, sends=(), written=None, slow=0.0):
        """main() --act with every step but `step` skipped, over the screen rows
        `res`. Once the step has sent, /terminals lists `listed`, the registry
        holds `registry` ({pane: session}) and each registry read moves the
        clock `slow` s. For nudge, the stubbed helper prints a row per
        (pane, label) in `sends` and writes the --rows-out row of the panes in
        `written` (default: all of them). Returns (exit code, output, reads by
        (phase, door), screen reads per pane once the watch began, prompts
        typed, keys written, the limit step's outcomes)."""
        state = {"phase": "screen"}  # -> "step" at main's prepare read, -> "watch" when aftercare starts
        reads, looked, typed, keyed, rec = {}, {}, [], [], Rec()
        rows_written = {t for t, _ in sends} if written is None else written

        def count(door):
            reads[(state["phase"], door)] = reads.get((state["phase"], door), 0) + 1

        def terminals():
            count("terminals")
            return [{"id": t} for t in listed]

        def open_rows():
            count("open_rows")
            clock.sleep(slow)
            return {t: {"claudeSessionId": sid} for t, sid in registry.items()}

        def prepare():
            state["phase"] = "step" if state["phase"] == "screen" else state["phase"]
            return "clear", ""

        def tail(tid, chars=30000):
            shown = screens.get(tid)
            if isinstance(shown, list):  # one screen per look once the watch began, the last one kept
                shown = shown[min(looked.get(tid, 0), len(shown) - 1)]
            if state["phase"] == "watch":
                looked[tid] = looked.get(tid, 0) + 1
                if isinstance(shown, Exception):  # a read the watch's own look must survive
                    raise shown
            return None if isinstance(shown, Exception) else shown

        def watched(*args, **kw):
            state["phase"] = "watch"
            return real_aftercare(*args, **kw)

        def helper(script, args):
            if not script.startswith("nudge-stopped-sessions"):
                raise AssertionError(f"{script} ran in a watch cell")
            path = args[args.index("--rows-out") + 1]
            for tid, label in sends:
                if tid in rows_written:
                    cfs.append_rows_out(path, {"terminal_id": tid, "action": "nudge",
                                               "action_outcome": outcome_of[label], "detail": {}})
            return 0, "".join(f"  {label:<7} {tid[:8]}  tab             acct           {tid} - selftest\n"
                              for tid, label in sends)

        cfs.terminals, cfs.open_rows, cfs.prepare_status, cfs.raw_tail = terminals, open_rows, prepare, tail
        g["PASS"], g["run_helper"], g["aftercare"] = rec, helper, watched
        g["submit"] = lambda tid, message: typed.append((tid, message)) or (True, "")
        g["write_keys"] = lambda tid, keys: keyed.append((tid, keys))
        nss.screen = lambda *_a, **_k: ([dict(r) for r in res], [], None)
        sys.argv = ["triage-sessions.py", "--act", "--skip", ",".join(s for s in STEPS if s != step)]
        out = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
            try:
                rc = main()
            except Exception as e:  # reported as this cell's exit, so the cells after it still run
                rc = f"main() raised {type(e).__name__}: {e}"
        return rc, out.getvalue(), reads, looked, typed, keyed, rec.limit

    cells = 0
    try:
        cfs.API = "http://127.0.0.1:9"
        cfs.readiness = lambda: ({}, None)
        cfs.transcript_facts = lambda row: None
        cfs.output_moving = lambda tid, seconds=3: False
        cfs.prompt_state = lambda raw, *, cols: ("empty", "")  # keyword-only, like the real one
        cfs.page_names = lambda: {}

        def no_read(*_a, **_k):
            raise AssertionError("a watch cell read GET /health")
        cfs.read = no_read
        g["ready_to_type"] = lambda tid, *_a, **_k: (True, "", None)
        g["time"] = clock
        # The account-usage read: UNKNOWN unless a cell says otherwise, so an open menu takes the Esc path.
        g["account_headroom"] = lambda: None
        # A slow registry: each read takes longer than the watch's wait split
        # over the batch. Every sent pane is still looked at and gets exactly one
        # row, the first one's turn showing only at its second look, so the wait
        # counts from after the setup read; the session ids come from the screen,
        # so setup reads the registry once for the panes the screen gave none, and
        # not at all when it gave every one; and no /terminals read resolves the
        # sent panes after the batch.
        for step, n, from_screen in (("nudge", 0, False), ("nudge", 1, False), ("nudge", 13, False),
                                     ("nudge", 13, True), ("limit", 0, False), ("limit", 1, False),
                                     ("limit", 13, False)):
            cells += 1
            case = f"slow registry, {step} batch of {n}" + (" with screen ids" if from_screen else "")
            wait = 60 if step == "nudge" else 90
            ids = [f"w{i:07d}-{step}" for i in range(n)]
            res = screen_rows("STOPPED" if step == "nudge" else "LIMITED",
                              [(t, f"s-{t}" if from_screen else None) for t in ids])
            screens = dict.fromkeys(ids, working)
            screens.update({t: [idle, working] for t in ids[:1]})
            rc, text, reads, looked, typed, keyed, _ = act(
                step, res, listed=ids, registry={t: f"s-{t}" for t in ids}, screens=screens,
                sends=[(t, "NUDGED") for t in ids], slow=wait / max(n, 1) + 1)
            rows, setup = watch_rows(text), reads.get(("watch", "open_rows"), 0)
            want_setup = 1 if n and not from_screen else 0
            if rows != {t[:8]: ["WORKING"] for t in ids} or any(looked.get(t, 0) < 1 for t in ids):
                bad.append(f"{case}: watch rows {rows}, screens read {looked}; want one WORKING row per pane, "
                           "each pane looked at")
            if setup != want_setup or reads.get(("step", "terminals"), 0) or rc or keyed:
                bad.append(f"{case}: setup read the registry {setup} time(s) (want {want_setup}), /terminals "
                           f"{reads.get(('step', 'terminals'), 0)} time(s) after the sends (want 0), exit {rc}, "
                           f"keys {keyed}")
        # One sweep always runs and always finishes: a watch with no time left
        # still looks at every pane once.
        cells += 1
        zero = [f"z{i:07d}-zero" for i in range(2)]
        cfs.terminals = lambda: [{"id": t} for t in zero]
        cfs.open_rows = lambda: {t: {"claudeSessionId": f"s-{t}"} for t in zero}
        cfs.raw_tail = lambda tid, chars=30000: working
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            left = real_aftercare(zero, argparse.Namespace(), "", wait_s=0)
        if watch_rows(out.getvalue()) != {t[:8]: ["WORKING"] for t in zero} or left:
            bad.append(f"a watch with no time left: rows {watch_rows(out.getvalue())}, {left} not completed; "
                       "want one sweep over every pane")
        # A pane the runner moved after its send, and one that closed: both
        # reach the watch, and the screen's session id finds the moved one's
        # new pane (HANDED); nothing holds the other's (GONE). A closed pane
        # whose session id neither the screen nor the registry knows is GONE
        # with that said, not "no other pane holds its session".
        for step in ("nudge", "limit"):
            cells += 1
            moved, gone, stay, new, orphan = (f"{c}0000001-{step}" for c in "mgsno")
            res = screen_rows("STOPPED" if step == "nudge" else "LIMITED",
                              [(moved, "s-moved"), (gone, "s-gone"), (stay, "s-stay"), (orphan, None)])
            rc, text, reads, looked, typed, keyed, outcomes = act(
                step, res, listed=[stay, new], registry={new: "s-moved", stay: "s-stay"},
                screens={stay: working, new: working}, sends=[(t, "NUDGED") for t in (moved, gone, stay, orphan)])
            rows, lines = watch_rows(text), text.splitlines()
            said = (any(ln.startswith(f"  HANDED  {moved[:8]}") and f"pane {new[:8]}" in ln for ln in lines)
                    and any(ln.startswith(f"  GONE    {gone[:8]}") and "no other pane holds" in ln for ln in lines)
                    and any(ln.startswith(f"  GONE    {orphan[:8]}") and "session id is unknown" in ln for ln in lines))
            if rows != {moved[:8]: ["HANDED"], gone[:8]: ["GONE"], stay[:8]: ["WORKING"], orphan[:8]: ["GONE"]} \
                    or not said:
                bad.append(f"moved mid-batch, {step}: watch rows {rows}; want HANDED to {new[:8]}, GONE, WORKING, "
                           f"GONE (session id unknown): {lines}")
            if step == "limit" and outcomes != {moved: "done", gone: "failed", stay: "done", orphan: "unknown"}:
                bad.append(f"moved mid-batch, limit: outcomes {outcomes}")
        # A pane that never resolves reads PENDING at the deadline, counted as
        # not completed with its outcome left sent_unconfirmed; so does a pane
        # whose redirect was typed and that then showed nothing more.
        for step in ("nudge", "limit"):
            cells += 1
            quiet, asked = f"q0000001-{step}", f"u0000001-{step}"
            res = screen_rows("STOPPED" if step == "nudge" else "LIMITED", [(quiet, "s-quiet"), (asked, "s-asked")])
            rc, text, reads, looked, typed, keyed, outcomes = act(
                step, res, listed=[quiet, asked], registry={quiet: "s-quiet", asked: "s-asked"},
                screens={quiet: idle, asked: unknown}, sends=[(quiet, "NUDGED"), (asked, "NUDGED")])
            lines, rows = text.splitlines(), watch_rows(text)
            said = (any(ln.startswith(f"  PENDING {quiet[:8]}  - no HANDED, REDIRECT, FAILED or WORKING reading "
                                      "within ") and ln.endswith("read the pane again with --report") for ln in lines)
                    and any(ln.startswith(f"  PENDING {asked[:8]}  - redirected, then no HANDED, FAILED or WORKING")
                            for ln in lines))
            redirects = [t for t, m in typed if m == NEXT_MOVE_FROM_MAIN]
            if rows != {quiet[:8]: ["PENDING"], asked[:8]: ["REDIRECT", "PENDING"]} or not said or rc != 1 \
                    or redirects != [asked]:
                bad.append(f"never resolves, {step}: watch rows {rows}, exit {rc}, redirected {redirects}: {lines}")
            if step == "limit" and outcomes != {quiet: "sent_unconfirmed", asked: "sent_unconfirmed"}:
                bad.append(f"never resolves, limit: outcomes {outcomes}, want both sent_unconfirmed")
        # Plan 2026-11-21-triage-sessions-watch-misses-a-spinner-drawn-without-esc-to-interrupt-and-closeout-grammar-admits-unfinished-work,
        # Phase 1: a nudged pane whose running spinner carries no `esc to interrupt` hint reads WORKING, not
        # PENDING, and the pass exits 0. SYNTHESIZED screen: repaint fragments, the counter, then the chrome.
        cells += 1
        bare = "h0000001-nohint"
        hintless = ("\u273bWorking\u2026\u2736\n\u273dWorking\u2026 (1m 14s \u00b7 \u21932.0k tokens)\n"
                    "\u276f \n  \u23f5\u23f5 bypass permissions on (shift+tab to cycle)\n")
        rc, text, reads, looked, typed, keyed, _ = act(
            "nudge", screen_rows("STOPPED", [(bare, "s-bare")]), listed=[bare], registry={bare: "s-bare"},
            screens={bare: hintless}, sends=[(bare, "NUDGED")])
        if watch_rows(text) != {bare[:8]: ["WORKING"]} or rc:
            bad.append(f"a hint-less running spinner: watch rows {watch_rows(text)}, exit {rc}; want WORKING, exit 0")
        # A look whose read raises (a torn body, which raw_tail does not catch)
        # keeps the pane for the next sweep and never ends the others' watch;
        # a pane whose every look fails reads PENDING, naming the failure.
        cells += 1
        once, always, fine = "e0000001-raise", "e0000002-raise", "e0000003-raise"
        torn = http.client.IncompleteRead(b"{")
        res = screen_rows("STOPPED", [(once, "s-1"), (always, "s-2"), (fine, "s-3")])
        rc, text, reads, looked, typed, keyed, _ = act(
            "nudge", res, listed=[once, always, fine], registry={once: "s-1", always: "s-2", fine: "s-3"},
            screens={once: [torn, working], always: [torn], fine: working},
            sends=[(t, "NUDGED") for t in (once, always, fine)])
        rows = watch_rows(text)
        if rows != {once[:8]: ["WORKING"], always[:8]: ["PENDING"], fine[:8]: ["WORKING"]} or rc != 1 \
                or not any(ln.startswith(f"  PENDING {always[:8]}") and "its last look failed: IncompleteRead" in ln
                           for ln in text.splitlines()):
            bad.append(f"a look that raises: watch rows {rows}, exit {rc}")
        # A look that raised AFTER it typed into the pane - the survey's 0 before a redirect, then a torn
        # screen read; the Esc on a limit menu the runner did not move, whose reply was torn - ends the pane
        # FAILED, naming the failure, and the pane is never looked at again, so nothing is typed twice. The
        # real write_keys runs and counts each write; only its POST is stubbed.
        cells += 1
        sv, mn, fine = "v0000001-typed", "m0000001-typed", "f0000001-typed"
        menu = ("You've hit your weekly limit\nWhat do you want to do?\n  \u276f1. Stop and wait for limit to reset\n"
                "   2. Resume when the limit resets\n Enter to confirm \u00b7 Esc to cancel")
        posted, seen = [], {}

        def typed_tail(tid, chars=30000):
            seen[tid] = seen.get(tid, 0) + 1
            if tid == sv and seen[tid] == 3:  # the survey check's re-read, after its 0 went out
                raise http.client.IncompleteRead(b"{")
            return {sv: unknown + "  " + SURVEY + "\n", mn: menu, fine: working}[tid]

        def post(tid, keys):
            posted.append((tid, keys))
            if keys == b"\x1b":  # the Esc reached the runner, and its reply did not come back
                raise http.client.IncompleteRead(b"{")
        g["write_keys"], g["post_keys"] = saved_g["write_keys"], post
        cfs.terminals = lambda: [{"id": t} for t in (sv, mn, fine)]
        cfs.raw_tail = typed_tail
        cfs.prepare_status = lambda: ("clear", "")
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            left = real_aftercare([sv, mn, fine], argparse.Namespace(), "", wait_s=60,
                                  sids={sv: "s-v", mn: "s-m", fine: "s-f"})
        rows, lines = watch_rows(out.getvalue()), out.getvalue().splitlines()
        if rows != {sv[:8]: ["FAILED"], mn[:8]: ["FAILED"], fine[:8]: ["WORKING"]} or left != 2 \
                or posted != [(sv, b"0"), (mn, b"\x1b")] \
                or not all(any(ln.startswith(f"  FAILED  {t[:8]}") and "raised after it typed" in ln
                               and "IncompleteRead" in ln for ln in lines) for t in (sv, mn)):
            bad.append(f"a look that raises after typing: watch rows {rows}, {left} not completed, keys posted "
                       f"{posted}; want FAILED, FAILED, WORKING with one 0 and one Esc: {lines}")
        g["post_keys"] = saved_g["post_keys"]
        # Plan 2026-11-12-a-limit-hit-by-a-background-subagent-shows-only-the-rate-limit-menu-so-the-pane-is-never-migrated,
        # Phase 2: the limit step over a LIMITED pane parked on an open usage-limit menu. It gets one Esc, and
        # the step waits for the runner's move before it types anything. Moved (the pane leaves /terminals and
        # another pane holds its session): HANDED, done, nothing typed and no second Esc, with the real
        # re-screen in place, which would read the closed pane SKIPPED. Closed with its session nowhere: GONE,
        # failed (unknown with no session id), again with the real re-screen in place and never reaching it.
        # Not moved, the menu gone: the re-screen and /next-move follow, as for any LIMITED row, unless a draft
        # sits at the prompt, which the real re-screen's real prompt read refuses. Not moved, the menu still
        # open - drawn as a raw stream whose option label is dim, which the real prompt read takes for an empty
        # prompt, or full-width on a 1000-column pane, which only a reader of the whole tail sees - a second
        # Esc, then the real re-screen refuses the row because the menu is open, so nothing is typed; it is
        # failed, not skipped, since Escs went in. A prepare that holds at the wait's last look leaves the menu
        # open: no second Esc, and the re-screen refuses. A runner call that raises - the read after the Esc,
        # the Esc POST, the second Esc POST, the re-screen, the /next-move POST - ends the row FAILED naming
        # that call, and the step goes on; a raise in the look before any Esc ends it SKIPPED. In every run
        # each Esc follows the menu look directly: the prepare read comes before the look, never between the
        # look and the key. The real write_keys counts each write; only its POST is stubbed.
        #
        # Plan 2026-11-14-the-overlord-chooses-wait-here-on-an-open-usage-limit-menu-by-its-text: a menu still
        # open after the hand-off wait gets its "Wait here, then continue automatically" option, chosen by its
        # text, in place of the second Esc: WAITING (done) once Claude's limit-wait banner shows, FAILED when the
        # menu stays open, and nothing typed after the key either way. A menu with no such row (a narrow pane
        # draws only option 1; MEASURED, pane 05cce5b3 2026-11-14) gets the second Esc as before. With no
        # account headroom the open menu gets the option at once, no Esc: WAITING, SENT? (the menu closed and no
        # banner shows) or FAILED (still open); a narrow menu still gets the Esc and the hand-off.
        open_cases = ("stays open", "second Esc raises", "held at the second look", "stays open, 1000 columns",
                      "no headroom, wait key raises",
                      "narrow, stays open", "wait key raises", "not moved, waits", "no headroom, banner",
                      "no headroom, no banner", "no headroom, stays open")
        narrow_cases = ("narrow, stays open", "second Esc raises", "no headroom, narrow")
        armed_menu = ("What do you want to do?\r❯1. Stop and wait for limit to reset\r2. Don’t continue "
                      "automatically\r3. Switch to usage credits\rEnter to confirm · Esc to cancel")  # SYNTHETIC
        banner = ("✻ Waiting for 1 background agent to finish\r  Usage limit reached · continuing "
                  "automatically at Nov 18, 9pm · esc to cancel\r❯ ")  # SYNTHETIC: the 2.1.304 bundle's words
        narrow = ("What do you want to do?\r❯1. Stop and wait for limit to reset\r"
                  "Enter to confirm · Esc to cancel")  # MEASURED: pane 05cce5b3, 2026-11-14, ANSI-stripped
        saved_judge = nss.judge

        def menu_cell(case, parked, heir):
            """One hand_off_limited run over `parked`. Returns (not completed, output lines, keys posted,
            prompts typed, panes re-screened, outcomes, the prepare/look/esc events in order)."""
            posted, prompts, rescreened, outcomes, events, flag = [], [], [], {}, [], {"rescreen": False}
            sid = None if case == "gone, no session id" else "s-parked"
            after = {"moved": [heir], "gone": [], "gone, no session id": []}.get(case, [parked])
            menu = {"stays open": cfs.LIMIT_MENU_RAW_DIM,
                    "stays open, 1000 columns": cfs.limit_menu_full_width(1000)}.get(case, cfs.LIMIT_MENU_SCREEN)
            menu = narrow if case in narrow_cases else menu
            menu = {"armed banner": banner, "armed menu": armed_menu}.get(case, menu)
            draft = (cfs.EMPTY_PROMPT_SCREEN + "\x1b[?25l\x1b[H\r\x1b[2C\x1b[17Bhalf\x1b[8Gtyped\x1b[14Gdraft"
                     "\r\x1b[47C\x1b[20;1H\x1b[18;19H\x1b[?25h")  # the prompt cases' differential draft

            def menu_terminals():
                if (posted and case == "read raises") or flag["rescreen"]:  # a read after the Esc
                    raise (http.client.IncompleteRead(b"{") if case == "read raises"
                           else urllib.error.URLError("timed out"))
                return [{"id": t} for t in (after if posted else [parked])]

            def post(tid, keys):
                posted.append((tid, keys))
                events.append("esc")
                if case == "Esc raises" or (case == "second Esc raises" and len(posted) == 2) \
                        or (case == "no headroom, wait key raises" and keys != b"\x1b") \
                        or (case == "wait key raises" and keys != b"\x1b"):
                    raise http.client.IncompleteRead(b"{")  # the key reached the runner; its reply did not come back

            def tail(tid, chars=30000):
                events.append("look")
                if case == "the menu look raises" and not posted:
                    raise http.client.IncompleteRead(b"{")
                if case == "armed during the probe" and flag.get("probed"):
                    return armed_menu
                if case == "re-screen raises" and posted:
                    flag["rescreen"] = True  # await_handoff's last look; the re-screen's first read raises
                    return idle
                if case == "a draft at the prompt" and posted:
                    return draft
                chose = any(k != b"\x1b" for _, k in posted)
                if chose and case in ("not moved, waits", "no headroom, banner"):
                    return menu + "\r" + banner  # the scrollback keeps the menu the banner follows
                if chose and case == "no headroom, no banner":
                    return idle
                if case in open_cases or not posted:
                    return menu
                return working if prompts else idle

            def prepare():
                events.append("prepare")
                return ("held", "held text") if (case == "held at the second look" and posted) or (
                    case == "held during the probe" and flag.get("probed")) else ("clear", "")

            def submit_stub(tid, message):
                prompts.append((tid, message))
                if case == "the /next-move POST raises":
                    raise http.client.IncompleteRead(b"{")  # e.read() of a refused POST, cut short
                return True, ""
            cfs.terminals, cfs.prepare_status, cfs.raw_tail = menu_terminals, prepare, tail
            cfs.open_rows = lambda: {t: {"claudeSessionId": sid} for t in (after if posted else [parked])}
            # The re-screen's verdict for a pane whose menu stays open, so its final look is reached.
            cfs.proc_table = lambda: {}
            cfs.classify = lambda *_a, **_k: ("LIMITED", ["an open usage-limit menu ends the screen"])
            if case == "the Esc unstuck it":  # its reset passed while the menu was up: the re-screen reads STOPPED
                cfs.classify = lambda *_a, **_k: ("STOPPED", [])
                nss.judge = lambda *_a, **_k: ("STOPPED", ["its usage limit reset"])
            g["write_keys"], g["post_keys"] = saved_g["write_keys"], post
            g["account_headroom"] = (lambda: events.append("headroom") or flag.update(probed=True) or False) \
                if case.startswith("no headroom") else (lambda: events.append("headroom") or flag.update(probed=True))
            g["ready_to_type"] = saved_g["ready_to_type"] if case in (
                "moved", "gone", "gone, no session id", "stays open", "re-screen raises", "a draft at the prompt",
                "held at the second look", "stays open, 1000 columns", "the Esc unstuck it",
                "narrow, stays open", "held during the probe") else (
                lambda tid, *_a, **_k: rescreened.append(tid) or (True, "", None))
            cfs.prompt_state = (saved_cfs["prompt_state"] if case in ("stays open", "a draft at the prompt",
                                                                      "stays open, 1000 columns",
                                                                      "narrow, stays open") else stub_prompt)
            g["submit"] = submit_stub
            g["aftercare"] = real_aftercare
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                try:
                    left = hand_off_limited([{"terminalId": parked, "name": "parked", "claudeSessionId": sid}],
                                            argparse.Namespace(idle_min=15, cooldown_hours=None), "", outcomes)
                except Exception as e:  # a raise out of the step is this cell's failure, not the selftest's end
                    left = f"hand_off_limited raised {type(e).__name__}: {e}"
            cfs.prompt_state = stub_prompt
            nss.judge = saved_judge
            g["account_headroom"] = lambda: None
            return left, out.getvalue().splitlines(), posted, prompts, rescreened, outcomes, events
        heir, ready_stub, stub_prompt, esc, two = "h0000001-menu", g["ready_to_type"], cfs.prompt_state, b"\x1b", b"2"
        chose2 = "chose option 2, 'Wait here, then continue automatically', by its text"
        refused_open = "Claude's usage-limit menu is open just before the send"
        for i, case in enumerate(("moved", "gone", "gone, no session id", "not moved", "stays open", "read raises",
                                  "Esc raises", "second Esc raises", "re-screen raises", "the menu look raises",
                                  "a draft at the prompt", "held at the second look", "stays open, 1000 columns",
                                  "the /next-move POST raises", "the Esc unstuck it", "narrow, stays open",
                                  "wait key raises", "not moved, waits", "no headroom, banner",
                                  "no headroom, no banner", "no headroom, stays open", "no headroom, narrow",
                                  "armed banner", "armed menu", "held during the probe", "armed during the probe",
                                  "no headroom, wait key raises"), 1):
            cells += 1
            parked = f"p{i:07d}-menu"
            left, lines, posted, prompts, rescreened, outcomes, events = menu_cell(case, parked, heir)
            p = parked[:8]
            want = {  # (not completed, outcome, prompts, re-screened, keys posted, line prefixes)
                "moved": (0, "done", [], [], [esc], [f"  HANDED  {p}  parked - the runner resumed the session in pane "
                                                       f"{heir[:8]} under another account"]),
                "gone": (1, "failed", [], [], [esc], [f"  GONE    {p}  parked - the pane closed, but no other pane "
                                                        "holds its session"]),
                "gone, no session id": (1, "unknown", [], [], [esc], [f"  GONE    {p}  parked - the pane closed; its "
                                                                       "session id is unknown"]),
                "not moved": (0, "done", [(parked, "/next-move")], [parked], [esc],
                              [f"  SENT    {p}  parked - /next-move", f"  WORKING {p}  - "]),
                "stays open": (1, "failed", [], [], [esc, two], [f"  FAILED  {p}  parked - the runner did not move "
                                                                  f"the session; {chose2}; the menu is still open"]),
                "read raises": (1, "failed", [], [], [esc], [f"  FAILED  {p}  parked - the hand-off read after its "
                                                               "Esc raised (IncompleteRead"]),
                "Esc raises": (1, "failed", [], [], [esc], [f"  FAILED  {p}  parked - the Esc on its usage-limit "
                                                              "menu raised (IncompleteRead"]),
                "second Esc raises": (1, "failed", [], [], [esc, esc], [f"  FAILED  {p}  parked - the second Esc on "
                                                                         "its usage-limit menu raised (IncompleteRead"]),
                "re-screen raises": (1, "failed", [], [], [esc], [f"  FAILED  {p}  parked - the re-screen raised "
                                                                    "(URLError"]),
                "the menu look raises": (1, "skipped", [], [], [], [f"  SKIPPED {p}  parked - the look for an open "
                                                                    "usage-limit menu raised (IncompleteRead"]),
                "a draft at the prompt": (1, "failed", [], [], [esc], [f"  SKIPPED {p}  parked - input prompt not "
                                                                         "empty just before the send (text"]),
                "held at the second look": (1, "failed", [], [], [esc], [f"  SKIPPED {p}  parked - re-screen: held "
                                                                           "text"]),
                "stays open, 1000 columns": (1, "failed", [], [], [esc, two], [f"  FAILED  {p}  parked - the runner "
                                                                                f"did not move the session; {chose2}"]),
                "narrow, stays open": (1, "failed", [], [], [esc, esc], [f"  SKIPPED {p}  parked - {refused_open}"]),
                "wait key raises": (1, "failed", [], [], [esc, two], [f"  FAILED  {p}  parked - the 2 that chooses "
                                                                       "the wait option on its usage-limit menu raised "
                                                                       "(IncompleteRead"]),
                "not moved, waits": (0, "done", [], [], [esc, two], [f"  WAITING {p}  parked - the runner did not "
                                                                      f"move the session; {chose2}; Claude shows"]),
                "no headroom, banner": (0, "done", [], [], [two], [f"  WAITING {p}  parked - no account has headroom"]),
                "no headroom, no banner": (1, "sent_unconfirmed", [], [], [two],
                                           [f"  SENT?   {p}  parked - no account has headroom", "no limit-wait banner"]),
                "no headroom, stays open": (1, "failed", [], [], [two], [f"  FAILED  {p}  parked - no account has "
                                                                          f"headroom, so nothing can take the session "
                                                                          f"over; {chose2}; the menu is still open"]),
                "armed banner": (0, "done", [], [], [], [f"  WAITING {p}  parked - Claude's auto-resume is already "
                                                         "armed"]),
                "armed menu": (0, "done", [], [], [], [f"  WAITING {p}  parked - Claude's auto-resume is already "
                                                       "armed"]),
                "held during the probe": (1, "skipped", [], [], [], [f"  SKIPPED {p}  parked - "]),
                "no headroom, wait key raises": (1, "failed", [], [], [two], [f"  FAILED  {p}  parked - the 2 that "
                                                                               "chooses the wait option"]),
                "armed during the probe": (0, "done", [], [], [], [f"  WAITING {p}  parked - Claude's auto-resume is "
                                                                   "already armed"]),
                "no headroom, narrow": (0, "done", [(parked, "/next-move")], [parked], [esc],
                                        [f"  SENT    {p}  parked - /next-move", f"  WORKING {p}  - "]),
                "the /next-move POST raises": (1, "failed", [(parked, "/next-move")], [parked], [esc],
                                               [f"  FAILED  {p}  parked - the /next-move POST raised (IncompleteRead"]),
                # the Esc unstuck it (the re-screen reads STOPPED): not a failure, nothing typed
                "the Esc unstuck it": (0, "skipped", [], [], [esc],
                                       [f"  SKIPPED {p}  parked - the Esc on its menu let it resume (unstuck); not "
                                        "typed this pass"])
            }[case]
            if (left, outcomes.get(parked), prompts, rescreened) != want[:4] \
                    or posted != [(parked, k) for k in want[4]] \
                    or not all(any(ln.startswith(w) or (j and w in ln) for ln in lines)
                               for j, w in enumerate(want[5])) \
                    or not all(i and events[i - 1] == "look" for i, ev in enumerate(events) if ev == "esc"):
                bad.append(f"a pane parked on the limit menu, {case}: {left} not completed, outcomes {outcomes}, "
                           f"keys posted {posted}, prompts {prompts}, re-screened {rescreened}, events {events}; "
                           f"want {want}: {lines}")
        # Every Esc goes out before any wait, and one shared deadline covers the wait: two panes
        # whose menus stay open and which the runner never moves cost one 30 s wait between them,
        # not one each, and both Escs are sent before the first /terminals read.
        cells += 1
        pair = ["c0000001-menu", "c0000002-menu"]
        order, started = [], clock.now
        cfs.terminals = lambda: order.append("read") or [{"id": t} for t in pair]
        cfs.prepare_status = lambda: ("clear", "")
        # The menus close once the Escs are in, so the shared wait is the only time spent.
        cfs.raw_tail = lambda tid, chars=30000: cfs.LIMIT_MENU_SCREEN if "read" not in order else "❯ "
        g["post_keys"] = lambda tid, keys: order.append(("esc", tid))
        g["write_keys"] = saved_g["write_keys"]
        g["ready_to_type"] = lambda *_a, **_k: (False, "held", None)
        pair_out, probes = {}, []
        g["account_headroom"] = lambda: probes.append(1)
        with contextlib.redirect_stdout(io.StringIO()):
            hand_off_limited([{"terminalId": t, "name": "pair", "claudeSessionId": f"s-{t}"} for t in pair],
                             argparse.Namespace(idle_min=15, cooldown_hours=None), "", pair_out)
        first_read = order.index("read") if "read" in order else len(order)
        g["account_headroom"] = lambda: None
        if order[:2] != [("esc", pair[0]), ("esc", pair[1])] or first_read < 2 or clock.now - started > 45 \
                or len(probes) != 1:
            bad.append(f"two panes parked on the limit menu: order {order[:6]}, {clock.now - started:.0f}s elapsed; "
                       "want both Escs before the first /terminals read and one shared 30s wait")
        g["post_keys"], g["ready_to_type"] = saved_g["post_keys"], ready_stub
        cfs.classify, cfs.proc_table = saved_cfs["classify"], saved_cfs["proc_table"]
        # await_handoff's state as its other two readers take it, read as hand_off_limited reads it, over the
        # menu drawn full-width on a 1000-column pane, which only a reader of the whole stripped tail sees. In
        # aftercare, a pane whose menu stays open is FAILED after one more Esc, and one that closes while its
        # hand-off is awaited, with its session nowhere, is GONE (failed: its session id is known). The name
        # step's poll reads a pane the runner moved as HANDED, one that closed with its session nowhere as
        # GONE, and one whose menu stays open as FAILED, after one more Esc.
        cells += 1
        stay, gone2, keyed2, outs2, sweeps = "a0000001-menu", "a0000002-menu", [], {}, []
        wide = cfs.limit_menu_full_width(1000)

        def state_terminals():  # gone2 is listed for aftercare's sweep only, then closes during its wait
            sweeps.append(1)
            return [{"id": stay}] + ([{"id": gone2}] if len(sweeps) == 1 else [])
        cfs.terminals, cfs.prepare_status, cfs.open_rows = state_terminals, (lambda: ("clear", "")), (lambda: {})
        cfs.raw_tail = lambda tid, chars=30000: wide
        g["write_keys"] = lambda tid, keys: keyed2.append((tid, keys))
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            left = real_aftercare([stay, gone2], argparse.Namespace(), "", wait_s=60, outcomes=outs2,
                                  sids={stay: "s-stay", gone2: "s-gone"})
        lines2 = out.getvalue().splitlines()
        polled, poll = [], "q0000001-poll"
        for heir2, listed2 in (("h0000002-poll", []), ("", []), ("", [poll])):
            cfs.terminals = lambda listed2=listed2: [{"id": t} for t in listed2]
            cfs.open_rows = lambda heir2=heir2: {heir2: {"claudeSessionId": "s-poll"}} if heir2 else {}
            polled.append(poll_one(poll, 0, "", {"name": "polled", "claudeSessionId": "s-poll"}, set(),
                                   argparse.Namespace(), "", {poll: {}}, {})[0])
        if (left, outs2, keyed2, polled) != (2, {stay: "failed", gone2: "failed"}, [(stay, two), (poll, two)],
                                              ["HANDED ", "GONE   ", "FAILED "]) \
                or not any(ln.startswith(f"  FAILED  {stay[:8]}") for ln in lines2) \
                or not any(ln.startswith(f"  GONE    {gone2[:8]}") and "no other pane holds its session" in ln
                           for ln in lines2):
            bad.append(f"await_handoff's state as aftercare and the poll read it: {left} not completed, outcomes "
                       f"{outs2}, keys {keyed2}, poll labels {polled}; want 2, FAILED and GONE both failed, the "
                       f"wait option's 2 to each open menu, HANDED, GONE, FAILED: {lines2}")
        # The same two readers when the wait option takes: the menu closes and Claude's limit-wait
        # banner shows, so aftercare reads WAITING (done, not a failure) and the poll WAITING too.
        cells += 1
        wt, keyed3, outs3 = "w0000001-menu", [], {}
        cfs.terminals, cfs.open_rows = (lambda: [{"id": wt}, {"id": poll}]), (lambda: {})
        cfs.raw_tail = lambda tid, chars=30000: wide + "\r" + banner if any(t == tid for t, _ in keyed3) else wide
        g["write_keys"] = lambda tid, keys: keyed3.append((tid, keys))
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            left3 = real_aftercare([wt], argparse.Namespace(), "", wait_s=60, limited=True, outcomes=outs3,
                                   sids={wt: "s-w"})
        polled3 = poll_one(poll, 0, "", {"name": "polled", "claudeSessionId": "s-poll"}, set(), argparse.Namespace(),
                           "", {poll: {}}, {})[0]
        detail3 = LIMIT_DETAIL.pop(wt, None)
        if (left3, outs3, keyed3, polled3) != (0, {wt: "done"}, [(wt, two), (poll, two)], "WAITING") \
                or (detail3 or {}).get("limit_step") != "waiting" \
                or not any(ln.startswith(f"  WAITING {wt[:8]}  - the runner did not move the session; {chose2}")
                           for ln in out.getvalue().splitlines()):
            bad.append(f"the wait option as aftercare and the poll read it: {left3} not completed, outcomes {outs3}, "
                       f"keys {keyed3}, poll label {polled3!r}; want 0, done, a 2 each, WAITING: {out.getvalue()}")
        # The sent panes come from the nudge helper's --rows-out rows, so a pane
        # this pass's screen never listed is watched too. That file's writer
        # warns and never raises: a sent pane with no row is matched by its
        # printed prefix against the screen rows; a skipped row is never
        # watched; a prefix nothing resolves reads PENDING.
        cells += 1
        a1, b1, x1, y1, k1 = "a0000001-out", "b0000001-out", "x0000001-out", "y0000001-out", "k0000001-out"
        res = screen_rows("STOPPED", [(a1, "s-a"), (b1, "s-b"), (k1, "s-k")])
        rc, text, reads, looked, typed, keyed, _ = act(
            "nudge", res, listed=[a1, b1, x1, y1, k1],
            registry={a1: "s-a", b1: "s-b", x1: "s-x", y1: "s-y", k1: "s-k"},
            screens=dict.fromkeys((a1, b1, x1, y1, k1), working),
            sends=[(a1, "NUDGED"), (b1, "SENT?"), (x1, "NUDGED"), (y1, "NUDGED"), (k1, "SKIPPED")],
            written={a1, y1, k1})
        rows = watch_rows(text)
        if rows != {a1[:8]: ["WORKING"], b1[:8]: ["WORKING"], x1[:8]: ["PENDING"], y1[:8]: ["WORKING"]} or rc != 1 \
                or not any(ln.startswith(f"  PENDING {x1[:8]}") and "not watched" in ln for ln in text.splitlines()):
            bad.append(f"sent panes from --rows-out, a row lost: watch rows {rows}, exit {rc}")
        # The name step's poll: one /terminals read and one registry read per
        # round, for every pane. Two rounds over three panes: /name runs in the
        # first, the reply and title read back in the second.
        cells += 1
        names = [f"n{i:07d}-name" for i in range(3)]
        polled = {"terminals": 0, "open_rows": 0}

        def count_terminals():
            polled["terminals"] += 1
            return [{"id": t} for t in names]

        def count_rows():
            polled["open_rows"] += 1
            return {t: {"claudeSessionId": f"s-{t}"} for t in names}
        cfs.terminals, cfs.open_rows = count_terminals, count_rows
        cfs.raw_tail = lambda tid, chars=30000: "\u23f5\u23f5 bypass permissions on (shift+tab to cycle)"
        cfs.read = lambda path, key, timeout=60: {"success": True,
                                                  "data": {"permissionAutoAccept": {"answered": True, "level": "on"}}}
        cfs.transcript_facts = lambda row: {"path": "p", "last_prompt": 10 ** 13, "final_text_at": 10 ** 13,
                                            "last_prompt_text": "<command-name>/name</command-name>",
                                            "final_text": "named"}
        g["ready_to_type"] = lambda tid, *_a, **_k: (True, "", {"path": f"{tid}.jsonl"})
        g["submit"] = lambda tid, message: (True, "")
        g["custom_title"] = lambda path: "a title"
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            got, n_failed = name_sessions([{"terminalId": t, "name": t, "claudeSessionId": f"s-{t}"} for t in names],
                                          argparse.Namespace(idle_min=15, cooldown_hours=None, name_timeout=10), "")
        if got != names or n_failed or polled != {"terminals": 2, "open_rows": 2}:
            bad.append(f"name poll over {len(names)} panes in 2 rounds: named {got}, {n_failed} failed, reads "
                       f"{polled}; want all named and one /terminals and one registry read per round")
        # The name step's poll over a pane whose /name met the usage-limit menu, which then closed during the
        # hand-off wait with its session nowhere: GONE, counted as a failure as the limit step and the watch
        # count it, with its pass-ledger outcome settled by the poll - failed, or unknown with no session id.
        cells += 1
        named3, settled3, lines3 = [], {}, []
        g["hold_line"], g["auto_accept_dial"] = (lambda tid, dial: ""), (lambda: (True, ""))
        g["ready_to_type"] = lambda tid, *_a, **_k: (True, "", {"path": f"{tid}.jsonl"})
        g["submit"], g["write_keys"] = (lambda tid, message: (True, "")), (lambda tid, keys: None)
        cfs.open_rows, cfs.prepare_status = (lambda: {}), (lambda: ("clear", ""))
        cfs.raw_tail = lambda tid, chars=30000: cfs.LIMIT_MENU_SCREEN
        for gone3, sid3 in (("g0000001-name", "s-g"), ("g0000002-name", None)):
            rounds = []

            def name_terminals(gone3=gone3, rounds=rounds):  # listed for the poll's first read, then closed
                rounds.append(1)
                return [{"id": gone3}] if len(rounds) == 1 else []
            cfs.terminals = name_terminals
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                got3, n3 = name_sessions([{"terminalId": gone3, "name": gone3, "claudeSessionId": sid3}],
                                         argparse.Namespace(idle_min=15, cooldown_hours=None, name_timeout=120), "",
                                         settled3)
            named3.append((got3, n3))
            lines3 += out.getvalue().splitlines()
        if named3 != [([], 1), ([], 1)] or settled3 != {"g0000001-name": "failed", "g0000002-name": "unknown"} \
                or not all(any(ln.startswith(f"  GONE    {t[:8]}") for ln in lines3)
                           for t in ("g0000001-name", "g0000002-name")):
            bad.append(f"the name step's poll, a pane gone after its limit menu: (named, failures) {named3}, "
                       f"settled {settled3}; want each counted, failed and unknown: {lines3}")
    except Exception as e:  # a cell that raises is a failure, never a crash of the selftest
        bad.append(f"watch selftest raised {type(e).__name__}: {e}")
    finally:
        sys.argv, nss.screen = saved_argv, saved_screen
        g.update(saved_g)
        for k, v in saved_cfs.items():
            setattr(cfs, k, v)
        shutil.rmtree(tmp, ignore_errors=True)
    for b in bad:
        print("FAIL " + b)
    return len(bad), cells


def reply_selftest():
    """Plan 2026-11-07-triage-sessions-ten-gaps-from-an-every-page-act-run Phase 5:
    the watch reads an "Unknown command" reply wherever it sits after the last
    /next-move echo, a spinner older than that reply is not a running turn, a
    PENDING row names the pane's last screen line, and the nudge step's watch
    rows ride the helper's own --rows-out row as detail.watch without touching
    its outcome. The fixtures are SYNTHESIZED (no temporary runner was used: no
    live reproduction). Returns (failures, cells)."""
    import contextlib
    import io
    bad, cells = [], 0
    rule = "─" * 220
    chrome = f"\n{rule}\n❯ \n{rule}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
    # SYNTHESIZED: a wide pane whose input box and status line, redrawn below the reply, put the reply more
    # than 600 characters from the end of the screen.
    wide = "✻ Worked for 2m 3s\n\n❯ /next-move\n  ⎿  " + UNKNOWN_NEXT_MOVE + "\n" + chrome * 2
    # SYNTHESIZED: a spinner frame redrawn after the last turn end and before the reply.
    stale = ("✻ Worked for 2m 3s\n✢ Thinking… (esc to interrupt)\n\n❯ /next-move\n  ⎿  "
             + UNKNOWN_NEXT_MOVE + "\n" + chrome)
    # an earlier /next-move's reply, then a new /next-move echo with no reply yet
    again = "❯ /next-move\n  ⎿  " + UNKNOWN_NEXT_MOVE + "\n❯ /next-move\n" + chrome
    for text, want in ((wide, True), (stale, True), (again, False), (chrome, False)):
        cells += 1
        if answered_unknown(text) != want:
            bad.append(f"answered_unknown({text[:40]!r}...) = {answered_unknown(text)}, want {want}")
    cells += 1
    if UNKNOWN_NEXT_MOVE in wide[-600:]:
        bad.append("the wide fixture must put the reply outside the last 600 characters")
    # Plan 2026-11-21-triage-sessions-watch-misses-a-spinner-drawn-without-esc-to-interrupt-and-closeout-grammar-admits-unfinished-work,
    # Phase 1: a running spinner drawn WITHOUT the `esc to interrupt` hint in the read window (measured: that
    # plan's Finding 1). SYNTHESIZED: before the reply it is stale; after it, the turn is running.
    nohint = "✽Working… (1m 14s · ↓2.0k tokens)\n"
    stale_nohint = "✻ Worked for 2m 3s\n" + nohint + "\n❯ /next-move\n  ⎿  " + UNKNOWN_NEXT_MOVE + "\n" + chrome
    for text, want in ((stale, False), (stale + "✢ Thinking… (esc to interrupt)\n", True),
                       ("✢ Thinking… (esc to interrupt)\n", True), (stale_nohint, False),
                       (stale_nohint + nohint, True), (nohint, True)):
        cells += 1
        if running_now(text) != want:
            bad.append(f"running_now({text[-50:]!r}) = {running_now(text)}, want {want}")
    for text, want in ((None, "no screen read"), (chrome, "last screen line '\\u23f5\\u23f5 bypass permissions on "
                                                          "(shift+tab to cycle)'"), ("\n \n", "screen blank")):
        cells += 1
        if last_screen_state(text) != want:
            bad.append(f"last_screen_state({text!r:.30}) = {last_screen_state(text)!r}, want {want!r}")
    # The watch over the wide and stale-spinner fixtures: one REDIRECT each (never WORKING), then PENDING
    # naming the last screen line, and the watch rows recorded for merge_watch. Every door is stubbed and the
    # clock is fake.
    g = globals()
    for label, screen in (("wide", wide), ("stale", stale)):
        saved_g = {k: g[k] for k in ("ready_for_redirect", "submit", "time", "limit_menu_open")}
        saved_cfs = {k: getattr(cfs, k) for k in ("terminals", "raw_tail", "open_rows")}
        tid = f"r0000001-{label}"
        try:
            g["time"] = FakeClock()
            g["ready_for_redirect"] = lambda t, term: (True, "")
            typed = []
            g["submit"] = lambda t, message, typed=typed: typed.append((t, message)) or (True, "")
            cfs.terminals = lambda tid=tid: [{"id": tid}]
            cfs.raw_tail = lambda t, chars=30000, screen=screen: screen
            cfs.open_rows = lambda tid=tid: {tid: {"claudeSessionId": "s-r"}}
            out, watch = io.StringIO(), {}
            with contextlib.redirect_stdout(out):
                left = aftercare([tid], argparse.Namespace(), "", sids={tid: "s-r"}, watch=watch)
        finally:
            g.update(saved_g)
            for k, v in saved_cfs.items():
                setattr(cfs, k, v)
        cells += 1
        pending = [ln for ln in out.getvalue().splitlines() if ln.startswith(f"  PENDING {tid[:8]}")]
        if watch_rows(out.getvalue()) != {tid[:8]: ["REDIRECT", "PENDING"]} or left != 1 \
                or typed != [(tid, NEXT_MOVE_FROM_MAIN)] or not pending or "last screen line" not in pending[0] \
                or watch.get(tid, {}).get("verdict") != "PENDING" or watch[tid].get("redirected") is not True:
            bad.append(f"the {label} Unknown command reply: rows {watch_rows(out.getvalue())}, left {left}, typed "
                       f"{typed}, watch {watch}: {out.getvalue()!r}")
    # merge_watch: the watch row lands in the helper's own nudge row as detail.watch; its outcome is untouched.
    cells += 1
    tmp = tempfile.mkdtemp(prefix="triage-merge-")
    path = os.path.join(tmp, "nudge.jsonl")
    try:
        cfs.append_rows_out(path, {"terminal_id": tid, "action": "nudge", "action_outcome": "done",
                                   "detail": {"sent": True}})
        cfs.append_rows_out(path, {"terminal_id": "other", "action": "nudge", "action_outcome": "skipped",
                                   "detail": {}})
        merge_watch(["--rows-out", path], {tid: {"verdict": "PENDING", "message": "x"}})
        rows, dropped = read_rows_file(path)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    by = {r["terminal_id"]: r for r in rows}
    if dropped or by[tid]["action_outcome"] != "done" or by[tid]["detail"] != {
            "sent": True, "watch": {"verdict": "PENDING", "message": "x"}} or "watch" in by["other"]["detail"]:
        bad.append(f"merge_watch: rows {rows}, dropped {dropped}")
    for b in bad:
        print("FAIL " + b)
    return len(bad), cells


def width_selftest():
    """The prompt reads around triage's sends (plan Phase 7, D3), over the
    SYNTHETIC idle Windows pane cfs.IDLE_CONPTY_PROMPT_SCREEN, whose empty prompt
    reads empty only when replayed at the pane's width: ready_to_type before a
    send, turn_done in the name poll and ready_for_redirect in the watch, each
    through the real cfs.prompt_state with wrap_cols held on its Windows arm,
    so no cell depends on the host. Then the watch's redirect, which needs the
    pane's /terminals row: a sweep whose /terminals read fails types nothing and
    the next sweep redirects; when every read fails the pane reads PENDING and
    says why. Every door is stubbed, submit only records, cfs.API points at a
    closed port as a backstop, and the clock is fake. Returns (failures, cells)."""
    import contextlib
    import io
    g = globals()
    bad, cells, typed = [], 0, []
    idle, cols = cfs.IDLE_CONPTY_PROMPT_SCREEN, cfs.CONPTY_FIXTURE_COLS
    term = {"id": "w0000001-width", "cols": cols}
    tid, real_wrap = term["id"], cfs.wrap_cols
    keys_cfs = ("API", "terminals", "readiness", "open_rows", "classify", "proc_table", "transcript_facts",
                "output_moving", "prepare_status", "raw_tail", "wrap_cols")
    keys_nss = ("external_signals", "judge", "row_facts", "runner_refusal")
    keys_g = ("screen_text", "submit", "write_keys", "time")
    saved_cfs = {k: getattr(cfs, k) for k in keys_cfs}
    saved_nss = {k: getattr(nss, k) for k in keys_nss}
    saved_g = {k: g[k] for k in keys_g}
    try:
        cfs.API = "http://127.0.0.1:9"
        cfs.terminals = lambda: [term]
        cfs.readiness = lambda: ({}, None)
        cfs.open_rows = lambda: {tid: {"claudeSessionId": "s-width"}}
        cfs.classify = lambda *a: ("ACTIVE", [])
        cfs.proc_table = lambda: {}
        cfs.transcript_facts = lambda row: {"path": "p", "final_text_at": 2, "final_text": "named",
                                            "pending_tool": False}
        cfs.output_moving = lambda tid, seconds=3: False
        cfs.prepare_status = lambda: ("clear", "")
        cfs.raw_tail = lambda tid, chars=30000: idle
        cfs.wrap_cols = lambda t, windows=None: real_wrap(t, windows=True)
        nss.external_signals = lambda *a, **k: None
        nss.row_facts = lambda *a: {}
        nss.judge = lambda *a: ("STOPPED", [])
        nss.runner_refusal = lambda tid: None
        g["screen_text"] = lambda tid, chars=3000: "\u276f /next-move\n  " + UNKNOWN_NEXT_MOVE + "\n"
        g["submit"] = lambda tid, message: typed.append((tid, message)) or (True, "")
        g["write_keys"] = lambda tid, keys: bad.append(f"a width cell wrote {keys!r} into {tid}")
        for name, call, want in (
                ("ready_to_type", lambda: ready_to_type(tid, 0, 48, "")[:2], (True, "")),
                ("turn_done", lambda: turn_done(tid, term, {"claudeSessionId": "s-width"}, 1), (True, "named")),
                ("ready_for_redirect", lambda: ready_for_redirect(tid, term), (True, ""))):
            cells += 1
            try:
                got = call()
            except Exception as e:  # a width passed by position raises TypeError: a failure, never a crash
                got = f"raised {type(e).__name__}: {e}"
            if got != want:
                bad.append(f"{name} over an idle Windows pane read at its width = {got!r}, want {want!r}")
        # The watch's redirect: the pane's row comes from the sweep's own /terminals read.
        for fails, want_typed, want_rows in ((1, [(tid, NEXT_MOVE_FROM_MAIN)], ["REDIRECT", "PENDING"]),
                                             (10 ** 6, [], ["PENDING"])):
            cells += 1
            typed.clear()
            reads = []

            def terminals(fails=fails, reads=reads):
                reads.append(1)
                if len(reads) <= fails:
                    raise urllib.error.URLError("selftest: refused")
                return [term]
            cfs.terminals, g["time"] = terminals, FakeClock()
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                left = aftercare([tid], argparse.Namespace(), "", sids={tid: "s-width"})
            rows = watch_rows(out.getvalue()).get(tid[:8], [])
            why = "the /terminals read failed, so the redirect's prompt check could not run"
            if typed != want_typed or rows != want_rows or left != 1 or \
                    (not want_typed and why not in out.getvalue()):
                bad.append(f"a watch whose first {fails} /terminals read(s) fail: typed {typed}, rows {rows}, "
                           f"{left} not completed; want {want_typed}, {want_rows}: {out.getvalue()!r}")
    finally:
        g.update(saved_g)
        for k, v in saved_cfs.items():
            setattr(cfs, k, v)
        for k, v in saved_nss.items():
            setattr(nss, k, v)
    for b in bad:
        print("FAIL " + b)
    return len(bad), cells


def build_parser():
    """This script's argument parser (--selftest is read before it). The
    selftest sets every option it takes and parses the close step's argv with
    close-finished-sessions.py's own parser."""
    ap = argparse.ArgumentParser()
    ap.add_argument("--act", action="store_true", help="run the steps; without it, report only")
    ap.add_argument("--skip", default="", help=f"comma-separated steps to leave out: {', '.join(STEPS)}")
    ap.add_argument("--max-name", type=int, default=0, help="sessions to name at most (default: no cap)")
    ap.add_argument("--max-nudge", type=int, default=0, help="nudges to send at most (default: no cap)")
    ap.add_argument("--name-timeout", type=int, default=600, help="seconds to wait for /name replies")
    ap.add_argument("--idle-min", type=int, default=15)
    ap.add_argument("--cooldown-hours", type=float, default=None,
                    help="the nudge step's backstop hours (default: nudge-stopped-sessions.py's own)")
    ap.add_argument("--only", default="", help="terminal id prefixes to limit every step to (layout: the pages holding them)")
    ap.add_argument("--tab", action="append", default=[], metavar="NAME",
                    help="limit every step to the sessions in the Terminal-page tab(s) of this name; repeatable")
    ap.add_argument("--port", help="runner API port (default $QONTINUI_RUNNER_API_PORT or 9876)")
    return ap


def main():
    for stream in (sys.stdout, sys.stderr):  # a piped Windows console is cp1252
        try:
            stream.reconfigure(encoding="utf-8", errors="backslashreplace")
        except (AttributeError, ValueError, OSError):
            pass
    if "--selftest" in sys.argv[1:]:
        return selftest()
    a = build_parser().parse_args()
    skip = {s for s in a.skip.split(",") if s}
    if skip - set(STEPS):
        print(f"unknown step(s): {', '.join(sorted(skip - set(STEPS)))}", file=sys.stderr)
        return 2
    if a.port:
        cfs.API = f"http://127.0.0.1:{a.port}"
    refused = PASS.begin(a, skip)
    if refused:
        return refused
    own = os.environ.get("QONTINUI_TERMINAL_ID", "")
    tabs = a.tab
    if any(not n.strip() for n in tabs):
        # Never drop a blank value: an empty selection would widen to every session.
        print("--tab needs a tab name; a blank one names no tab", file=sys.stderr)
        return 2
    if tabs:
        # Resolve the tab names to their terminals' full ids, which then scope
        # every step (and every helper) exactly as --only does.
        pages = cfs.page_names()
        if not pages:
            print(f"UNKNOWN: --tab given but the tab names of the runner at {cfs.API} could not be read "
                  "(its page list is only read from WebKitGTK storage)", file=sys.stderr)
            return 3
        hit, missing = tab_pages(pages, tabs)
        if missing:
            print(f"no tab named {', '.join(repr(m) for m in missing)}; tabs: "
                  + ", ".join(sorted({repr(n) for n in pages.values()})), file=sys.stderr)
            return 2
        try:
            # The runner UI shows a terminal with no pageId on the "default" page.
            ids = [t["id"] for t in cfs.terminals() if (t.get("pageId") or "default") in hit
                   and (not a.only or any(t["id"].startswith(o) for o in a.only.split(",") if o))]
        except (*cfs.READ_ERRORS, http.client.HTTPException) as e:
            print(f"UNKNOWN: could not read the runner at {cfs.API}: {e}", file=sys.stderr)
            return 3
        print(f"tab {', '.join(repr(n) for n in tabs)}: {len(hit)} tab(s), {len(ids)} terminal(s)")
        if not ids:
            print(f"no terminal on this runner is in those tabs (page id(s) {', '.join(sorted(hit))}); "
                  "nothing to triage")
            return 0
        a.only = ",".join(ids)
    PASS.screening()
    try:
        terms = [t for t in cfs.terminals() if any(t["id"].startswith(o) for o in a.only.split(",") if o)]
        res, warnings, ready_err = nss.screen(a.idle_min, [o for o in a.only.split(",") if o], a.cooldown_hours,
                                              False)
        rows = cfs.open_rows()
    except (*cfs.READ_ERRORS, http.client.HTTPException) as e:
        print(f"UNKNOWN: could not read the runner at {cfs.API}: {e}", file=sys.stderr)
        return 3
    PASS.screened(res)
    for w in warnings:
        print("WARNING: " + w)
    counts = {}
    for r in res:
        counts[r["verdict"]] = counts.get(r["verdict"], 0) + 1
    print("verdicts: " + ", ".join(f"{v}={n}" for v, n in sorted(counts.items())))
    if a.act and ready_err:
        print("UNKNOWN: --act refused - GET /restart-readiness could not be read", file=sys.stderr)
        return 3
    prep, prep_text = cfs.prepare_status()
    if prep != "clear":
        print("WARNING: " + prep_text)
    if a.act and prep == "unknown":
        print(f"UNKNOWN: --act refused - {prep_text}", file=sys.stderr)
        return 3
    for step in typing_steps_held(prep, skip):
        print(f"\n== {step} (held: a restart prepare is in force, so this step types into nothing)")
        PASS.step(step, held="restart prepare in force")
        skip.add(step)

    failed = 0
    by_runner = None if "close" in skip else runner_closes(a)
    if by_runner is not None:
        failed += by_runner
        skip.add("close")  # the step below is an older runner's
    if "close" not in skip:
        # The prediction is the closer's own: the close screen's verdict against its CLOSABLE set.
        closable = would_close(res, ready_err)
        PASS.step("close", candidates=len(closable))
        if a.act:
            print(f"\n== close ({len(closable)} closable at screen time; close-finished-sessions.py re-screens "
                  "each row before its DELETE)")
        else:
            print(f"\n== close ({len(closable)} closable)")
            if ready_err:
                print("  " + CLOSE_REFUSED_UNREADABLE)
        list_custody(res)
        if a.act:
            code, _ = run_helper("close-finished-sessions.py", close_argv(a, PASS.rows_out("close")))
            failed += code != 0
            PASS.step("close", exit=code)
        else:
            for r in closable:
                print(f"  would close {r['terminalId'][:8]}  {r['tab']:<14.14}  {r['name'][:50]} ({r['screen']})")
        # Structurally finished rows a screen rule holds, with their finish_stranded
        # code: the close helper's own section, over the same screened rows.
        cfs.print_stranded(res)

    if "limit" not in skip:
        limited = [r for r in res if r["verdict"] == "LIMITED"]
        print(f"\n== limit ({len(limited)} LIMITED)")
        PASS.step("limit", candidates=len(limited))
        if a.act:
            limit_outcomes = {}
            failed += hand_off_limited(limited, a, own, limit_outcomes) > 0
            PASS.handed_off(limited, limit_outcomes)
        else:
            for r in limited:
                print(f"  would hand off {r['terminalId'][:8]}  {r['tab']:<14.14}  {r['name'][:50]}")

    named = []
    if "name" not in skip:
        unnamed = []
        for r in res:
            row = rows.get(r["terminalId"])
            tx = cfs.transcript_facts(row) if row and r["verdict"] == "STOPPED" else None
            if tx and not custom_title(tx["path"]):
                unnamed.append(r)
        # A /name turn replaces the final message the nudge screen reads, so
        # only sessions this run will also nudge are named: none when the nudge
        # step is skipped, and no more than the nudge budget.
        caps = [c for c in (a.max_name, a.max_nudge) if c]
        cap = 0 if "nudge" in skip else min(caps) if caps else len(unnamed)
        targets = unnamed[:cap]
        why = " (none: the nudge step is skipped)" if "nudge" in skip else ""
        print(f"\n== name ({len(unnamed)} STOPPED with no title, naming {len(targets)}){why}")
        PASS.step("name", candidates=len(unnamed), targets=len(targets))
        if a.act:
            SUBMITTED.clear()  # what the name step types, alone
            name_outcomes = {}
            named, n_failed = name_sessions(targets, a, own, name_outcomes)
            failed += n_failed > 0
            PASS.named(targets, named, dict(SUBMITTED), name_outcomes)
        else:
            name_report(targets)

    if "layout" not in skip:
        print("\n== layout (trim each page to its tabs)")
        # Under --only (and --tab, which sets it), trim only the pages holding those terminals.
        pages = sorted({t.get("pageId") or "default" for t in terms})
        if a.only and not pages:
            print("  no page holds a terminal --only names; nothing to trim")
        else:
            code, _ = run_helper("runner-layout.py", layout_argv(a, pages if a.only else [], res, skip, ready_err))
            failed += code != 0
            PASS.step("layout", pages=len(pages) if a.only else "all", exit=code)

    if "nudge" not in skip:
        print(f"\n== nudge ({counts.get('STOPPED', 0)} STOPPED)")
        PASS.step("nudge", candidates=counts.get("STOPPED", 0))
        # Listed first. STUCK, a session /next-move could not move three times
        # running, is for the operator and never nudged, and so is a HELD row whose
        # finish a screen rule holds (its finish_stranded code). CONTRADICTED, a
        # finish the session's own record contradicts (the close screen's verdict),
        # is nudged, so /next-move reconciles the two signals.
        for label, r in operator_rows(res):
            code = f"{r['reason_code']} " if label == "HELD" else ""
            print(f"  {label:<12} {r['terminalId'][:8]}  {r['tab']:<14.14}  {r['name'][:50]} - "
                  f"{'nudged: ' if label == 'CONTRADICTED' else ''}{code}{cfs.fit_reasons(r['reasons'], 160)}")
        if a.act:
            cap = ["--cooldown-hours", str(a.cooldown_hours)] if a.cooldown_hours is not None else []
            port = ["--port", a.port] if a.port else []
            sends = 0
            # The named sessions go first and take their share of --max-nudge
            # before anything else, so a session this run named is never left
            # un-nudged. Their /name turn just ended, so the idle floor is off
            # for this pass only; the general pass then reads them BUSY by the
            # idle floor (their /next-move turn has just started) and skips them.
            if named:
                print("  -- the sessions named above, with the idle floor off")
                rows_out = PASS.rows_out("nudge")  # the watch reads the sent panes' full ids from it
                code, out = run_helper("nudge-stopped-sessions.py",
                                       ["--send", "--only", ",".join(named), "--idle-min", "0"] + cap + port
                                       + rows_out)
                failed += code != 0
                sends = sum(line.startswith(("  NUDGED", "  SENT?")) for line in out.splitlines())
                failed += watch_nudged(rows_out, out, res, a, own) > 0
            left = a.max_nudge - sends if a.max_nudge else 0
            if not a.max_nudge or left > 0:
                if named:
                    print("  -- every other STOPPED session")
                rows_out = PASS.rows_out("nudge")
                code, out = run_helper("nudge-stopped-sessions.py",
                                       ["--send"] + cap + common(a) + (["--max", str(left)] if a.max_nudge else [])
                                       + rows_out)
                failed += code != 0
                failed += watch_nudged(rows_out, out, res, a, own) > 0
        else:
            for r in res:
                if r["verdict"] == "STOPPED":
                    print(f"  would nudge {r['terminalId'][:8]}  {r['tab']:<14.14}  {r['name'][:50]}")
    return 1 if failed else 0



# ---------------------------------------------------------------- pass ledger
# One record per run in coord.overlord_passes and one row per screened terminal
# in coord.overlord_pass_rows, so the overlord's flow (time to close, what a
# nudge does, what never moves) is measured rather than remembered. Plan
# 2026-10-23-the-overlord-keeps-no-record-of-session-flow-so-its-development-runs-on-anecdote.
WRITE_TOOL = "coord_overlord_pass_record"
READ_TOOL = "coord_query_overlord_passes"
# The action a step's row records (the coord.overlord_pass_rows `action` set).
STEP_ACTIONS = {"close": "close", "limit": "limit_handoff", "name": "name", "nudge": "nudge"}
ACTIONS = set(STEP_ACTIONS.values()) | {"layout"}
OUTCOMES = ("done", "sent_unconfirmed", "skipped", "failed", "unknown")
VERDICT_RE = re.compile(r"^[A-Z][A-Z-]*$")
# Verdicts whose finish time (coord's, else the runner marker's) is the time the
# row has been in that state since.
SINCE_FINISHED = {"FINISHED", "EXITED-FINISHED"}
TEXT_MAX = 256
# coord's ledger reason-code grammar (qontinui-coord overlord_passes.rs is_reason_code, MAX_REASON_CODES).
REASON_CODE_RE = re.compile(r"[a-z][a-z0-9_.]*")  # always fullmatch: `$` would admit a trailing newline
REASON_CODES_MAX = 32
REASONS_MAX, REASON_CHARS = 3, 160
# coord-revive.sh `call` takes the arguments as ONE argv entry (at most 128 KiB
# on Linux) or, on Windows, one environment variable (32767 characters). A pass
# larger than that cannot go through the session's door at all, so it goes to
# coord's /mcp door directly: nothing would have been sent.
PROXY_ARG_MAX = 32000 if sys.platform == "win32" else 120000
COORD_URL_DEFAULT = "https://coord.qontinui.io"
LOOPBACK = {"127.0.0.1", "::1"}
# coord-revive.sh `call` verdicts that say the session's door did NOT carry the
# call to coord, so the pass may go to coord's own /mcp door instead: the runner
# proxy refused the tool (its HTTP 403 / JSON-RPC -32601
# COORD_MCP_PROXY_METHOD_NOT_ALLOWED), nothing listened on its port (curl exit
# 7), the forwarder refused the nonce or refused out of its own dead credential
# (401), it withheld the call while its credential refreshed (503), or the
# session has no provisioned nonce at all. A re-send is safe besides: coord
# answers a replayed pass_id `replayed` and writes nothing. Any other failure (a
# timeout, an RPC_ERROR, a 5xx from coord) may have reached coord and is
# reported UNKNOWN. Each verdict is matched in the WHOLE line coord-revive.sh
# printed (SignalUnknown.door_verdict), never the 80-character excerpt, and the
# text beside each token is what coord-revive.sh's source prints it with: the
# selftest reads the script and fails when a reword would silently disable this.
NOT_CARRIED_VERDICTS = {
    "METHOD_NOT_ALLOWED": 'echo "METHOD_NOT_ALLOWED (',
    "CONNECT_REFUSED": 'echo "CONNECT_REFUSED (',
    "CREDENTIAL_REFRESHING": 'echo "CREDENTIAL_REFRESHING (',
    "COORD_MCP_PROXY_UNAUTHORIZED": '-> COORD_MCP_PROXY_UNAUTHORIZED (',
    "RUNNER_CREDENTIAL_": '-> RUNNER_CREDENTIAL_$(',
    "NO_PROXY_CONFIG": '-> NO_PROXY_CONFIG (',
}
DOOR_VERDICT_LINE = 'echo "coord-revive: $VERB -> $VV ('
_NOT_CARRIED_ALTS = "|".join(re.escape(k) + ("[A-Z_]+" if k.endswith("_") else "") for k in NOT_CARRIED_VERDICTS)
NOT_CARRIED_RE = re.compile(rf"^coord-revive: call -> (?:{_NOT_CARRIED_ALTS}) \(")
# nss.coord_call's own message when there is no coord-revive.sh to run at all.
NO_DOOR = "no coord-revive.sh beside this script"


def door_never_carried(err):
    """True when a coord_call failure proves the call never reached coord."""
    return str(err).startswith(NO_DOOR) or bool(NOT_CARRIED_RE.match(getattr(err, "door_verdict", None) or ""))
LOCK_BUSY = 4
# Windows locks a byte range, and a locked range cannot be read by anyone else:
# the lock sits far past the holder line at offset 0, which stays readable.
LOCK_OFFSET = 1 << 30


def rfc3339(t):
    return t.astimezone(dt.timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")


def _text(value):
    return value[:TEXT_MAX] if isinstance(value, str) and value else None


def pass_row(r, observed_at):
    """The coord.overlord_pass_rows row for one screened terminal `r` (a row of
    nss.screen()), before any step acted on it. Pure, apart from the clock
    finish_since reads for its plausibility bound. The reason codes are the
    ones its reasons carry (cfs.coded), kept to what coord accepts, because one
    bad word would refuse the whole pass; the prose rides in detail.reasons.

    state_since_ms prefers coord's finish time, as close-finished-sessions does:
    a finish made through coord alone leaves no runner marker, and a re-finish on
    a runner build predating the restamp leaves the marker at the first finish.
    It is read only while coord's status IS finished, because sessionStatusSince
    dates whatever status the row is in, and a row FINISHED on the runner marker
    alone may read `working` there. It is cfs.finish_since, so a stamp still
    ahead of this clock proves skew and is not used, the same rule as classify.
    An EXITED-FINISHED row has left /restart-readiness, so it carries no coord
    time and the marker dates it."""
    sid, fin, verdict = r.get("claudeSessionId"), r.get("finishedAt"), r["verdict"]
    since = None
    if verdict in SINCE_FINISHED:
        since = cfs.finish_since(r, r.get("sessionStatus") == "finished")
        if since is None and isinstance(fin, (int, float)) and not isinstance(fin, bool) and fin > 0:
            since = int(fin)
    screen = r.get("screen")
    progress = r.get("progress_since_nudge")
    measured = r.get("nudge_measured_at")
    measured = (rfc3339(dt.datetime.fromtimestamp(measured / 1000, dt.timezone.utc))
                if isinstance(progress, bool) and isinstance(measured, (int, float))
                and not isinstance(measured, bool) and 0 < measured < 4102444800000 else None)
    row = {
        "terminal_id": r["terminalId"],
        "observed_at": observed_at,
        "claude_session_id": sid if isinstance(sid, str) and nss.UUID_RE.match(sid) else None,
        "session_name": _text(r.get("name")),
        "tab": _text(r.get("tab")),
        "account": _text(r.get("account")) if r.get("account") != "?" else None,
        "screen_verdict": screen if isinstance(screen, str) and VERDICT_RE.match(screen) else None,
        "verdict": verdict,
        "reason_codes": [c for c in cfs.codes_of(r.get("reasons"))
                         if REASON_CODE_RE.fullmatch(c) and len(c) <= TEXT_MAX][:REASON_CODES_MAX],
        "state_since_ms": since,
        "progress_since_nudge": progress if isinstance(progress, bool) else None,
        "action": "none",
        "action_outcome": None,
        "detail": {"reasons": [str(x)[:REASON_CHARS] for x in (r.get("reasons") or [])[:REASONS_MAX]]},
    }
    # Sent only when known: absent and null mean the same UNKNOWN to coord, and
    # a coord predating the field refuses the KEY, so an unmeasured row stays
    # writable there.
    if measured:
        row["nudge_measured_at"] = measured
    return row


def apply_events(rows, events):
    """Set each row's action and outcome from the steps' acted rows, taken in
    the order the steps ran, so the LAST step that acted on a terminal names
    the row's action; each step's own detail is kept under its action. Pure.
    Returns the count of events dropped (a terminal the screen did not list, or
    an action or outcome outside the ledger's vocabulary)."""
    by_id = {r["terminal_id"]: r for r in rows}
    dropped = 0
    for ev in events:
        row = by_id.get(ev.get("terminal_id"))
        if row is None or ev.get("action") not in ACTIONS or ev.get("action_outcome") not in OUTCOMES:
            dropped += 1
            continue
        row["action"], row["action_outcome"] = ev["action"], ev["action_outcome"]
        if isinstance(ev.get("detail"), dict):
            row["detail"] = dict(row["detail"], **{ev["action"]: ev["detail"]})
    return dropped


def step_tallies(step_counts, events):
    """step_counts with each step's acted rows counted by outcome. Pure."""
    out = {k: dict(v) for k, v in step_counts.items()}
    by_action = {v: k for k, v in STEP_ACTIONS.items()}
    for ev in events:
        step = by_action.get(ev.get("action"))
        if step and ev.get("action_outcome") in OUTCOMES:
            tally = out.setdefault(step, {})
            tally[ev["action_outcome"]] = tally.get(ev["action_outcome"], 0) + 1
    return out


def read_rows_file(path):
    """The acted rows a helper wrote to its --rows-out file, and the count of
    lines that were not a JSON object. An absent file is no rows: the helper
    acted on nothing, or exited before its acting loop."""
    rows, bad = [], 0
    try:
        with open(path, encoding="utf-8", errors="replace") as f:
            lines = f.read().splitlines()
    except OSError:
        return rows, bad
    for line in lines:
        try:
            ev = json.loads(line)
        except ValueError:
            ev = None
        if isinstance(ev, dict):
            rows.append(ev)
        else:
            bad += 1
    return rows, bad


def blob_shas(paths):
    """{path: git blob sha} via one `git hash-object`; None for each when git
    cannot answer. hash-object needs no repository, so the provisioned skill
    copy hashes as well as a checkout."""
    try:
        p = subprocess.run(["git", "hash-object", "--", *paths], capture_output=True, timeout=30,
                           env=nss.git_scope_env(), check=False)
        shas = p.stdout.decode("utf-8").split() if p.returncode == 0 else []
    except (OSError, subprocess.TimeoutExpired, UnicodeDecodeError):
        shas = []
    return dict(zip(paths, shas)) if len(shas) == len(paths) else {x: None for x in paths}


def command_doc_path(name):
    """.claude/commands/<name> beside this script: the repository's
    (scripts/ -> .claude/commands/) or the provisioned skills tree's
    (.claude/skills/command-scripts/_scripts/ -> .claude/commands/). None when neither exists."""
    for rel in ((os.pardir, ".claude", "commands"), (os.pardir, os.pardir, os.pardir, "commands")):
        c = os.path.normpath(os.path.join(_here, *rel, name))
        if os.path.isfile(c):
            return c
    return None


def next_move_path():
    """.claude/commands/next-move.md beside this script (command_doc_path)."""
    return command_doc_path("next-move.md")


def overlord_versions(runner_sha):
    """The blob sha of each overlord script as run, and the runner's git sha."""
    files = {n: os.path.join(_here, n) for n in ("triage-sessions.py", "nudge-stopped-sessions.py",
                                                 "close-finished-sessions.py", "runner-layout.py")}
    nm = next_move_path()
    shas = blob_shas([p for p in files.values()] + ([nm] if nm else []))
    out = {n: shas[p] for n, p in files.items()}
    out["next-move.md"] = shas[nm] if nm else None
    out["runner_git_sha"] = runner_sha
    return out


def runner_build():
    """The runner's gitSha from /health, or None when it cannot be read. Never
    raises: the ledger must not take the run down with it."""
    try:
        sha = cfs.read("/health", "data.gitSha", timeout=20)
    except Exception:  # noqa: BLE001 - READ_ERRORS leaves out a response cut mid-read
        return None
    return sha if isinstance(sha, str) and sha else None


# Two reads of ONE runner process derive starts that differ: now - uptimeSeconds
# carries whole-second truncation plus the /health read's own latency, which
# reaches seconds under load. Starts closer than this are one process. coord's
# flow engine compares across passes with the same bound
# (RUNNER_START_TOLERANCE_SECS in qontinui-coord overlord_passes.rs).
# uptimeSeconds runs on the runner's MONOTONIC clock, so a suspend or an NTP step
# also moves the derived start; that fails closed (the absences read unproven).
RUNNER_START_TOLERANCE_S = 30


def runner_started():
    """When the runner PROCESS started, as an aware UTC datetime: now minus
    /health uptimeSeconds. None when it cannot be read. Never raises."""
    try:
        up = cfs.read("/health", "data.uptimeSeconds", timeout=20)
    except Exception:  # noqa: BLE001 - READ_ERRORS leaves out a response cut mid-read
        return None
    if isinstance(up, bool) or not isinstance(up, (int, float)) or up < 0:
        return None
    return dt.datetime.now(dt.timezone.utc) - dt.timedelta(seconds=up)


def same_runner_start(before, after):
    """The start to record for a screen read between two derived starts: the
    earlier read when both are known and within the tolerance, else None (a
    restart during the screen, or a failed read: UNKNOWN)."""
    if before is None or after is None:
        return None
    return before if abs((after - before).total_seconds()) <= RUNNER_START_TOLERANCE_S else None


def runner_port():
    """The port of the runner this run reads (cfs.API), or None when it is not a valid port."""
    try:
        port = urllib.parse.urlsplit(cfs.API).port
    except ValueError:
        return None
    return port if port and 1 <= port <= 65535 else None


# ---------------------------------------------------------------- pass lock
def lock_path(port, lock_dir=None):
    return os.path.join(lock_dir or os.path.join(os.path.expanduser("~"), ".qontinui"),
                        f"triage-sessions.{port}.lock")


def read_holder(fd):
    """The holder line at the head of a lock file, as text for the BUSY message."""
    try:
        os.lseek(fd, 0, os.SEEK_SET)
        line = os.read(fd, 4096).decode("utf-8", errors="replace").split("\n", 1)[0]
        h = json.loads(line)
    except (OSError, ValueError):
        return "holder unreadable"
    if not isinstance(h, dict):
        return "holder unreadable"
    return f"pid {h.get('pid')}, started {h.get('started_at')}, pass {h.get('pass_id')}"


def take_lock(path, holder):
    """(fd, None) holding the exclusive lock on `path`, with `holder` written at
    its head; or (None, holder text) when another process holds it. Non-blocking.
    OSError when the file cannot be opened or locked for any other reason."""
    os.makedirs(os.path.dirname(path), exist_ok=True)
    fd = os.open(path, os.O_RDWR | os.O_CREAT, 0o644)
    try:
        if os.name == "nt":
            import msvcrt
            os.lseek(fd, LOCK_OFFSET, os.SEEK_SET)
            msvcrt.locking(fd, msvcrt.LK_NBLCK, 1)
        else:
            import fcntl
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except (BlockingIOError, PermissionError):  # held: flock's EWOULDBLOCK, msvcrt's EACCES
        held = read_holder(fd)
        os.close(fd)
        return None, held
    except OSError:
        os.close(fd)
        raise
    data = (json.dumps(holder) + "\n").encode()
    os.lseek(fd, 0, os.SEEK_SET)
    os.write(fd, data)
    if os.name != "nt":  # a Windows reader takes the first line only, so a longer stale tail is harmless
        os.ftruncate(fd, len(data))
    return fd, None


def release_lock(fd):
    try:
        if os.name == "nt":
            import msvcrt
            os.lseek(fd, LOCK_OFFSET, os.SEEK_SET)
            msvcrt.locking(fd, msvcrt.LK_UNLCK, 1)
    except OSError:
        pass
    finally:
        os.close(fd)


# ---------------------------------------------------------------- pass write
def jwt_exp(token):
    """The `exp` claim of a JWT (epoch seconds), or None when unreadable. The
    payload is decoded, never verified: coord verifies; this only skips a token
    that is plainly expired."""
    parts = token.split(".")
    if len(parts) != 3:
        return None
    try:
        claims = json.loads(base64.urlsafe_b64decode(parts[1] + "=" * (-len(parts[1]) % 4)))
    except ValueError:
        return None
    exp = claims.get("exp") if isinstance(claims, dict) else None
    return exp if isinstance(exp, (int, float)) and not isinstance(exp, bool) else None


def device_jwt(now_s=None, home=None):
    """(token, source) of the first device JWT that has not expired, from
    $COORD_DEVICE_JWT then ~/.qontinui/coord-device-jwt; or (None, what each
    source was). Never mints, and never prints a token.

    jwt-cascade-selection: each static source is gated on its own decoded
    `exp` (jwt_exp, with 30 s of margin) and an expired one is skipped, so a
    stale $COORD_DEVICE_JWT never shadows a live file token behind it."""
    now_s = time.time() if now_s is None else now_s
    path = os.path.join(home or os.path.expanduser("~"), ".qontinui", "coord-device-jwt")
    try:
        with open(path, encoding="utf-8", errors="replace") as f:
            from_file = f.read()
    except OSError:
        from_file = None
    tried = []
    for src, raw in (("$COORD_DEVICE_JWT", os.environ.get("COORD_DEVICE_JWT")), (path, from_file)):
        tok = "".join((raw or "").split())
        exp = jwt_exp(tok) if tok else None
        if not tok:
            tried.append(f"{src} absent")
        elif exp is None:
            tried.append(f"{src} has no readable exp")
        elif exp <= now_s + 30:
            tried.append(f"{src} expired")
        else:
            return tok, src
    return None, "; ".join(tried)


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    """Follow no redirect: urllib's default re-issues the request, Authorization
    header and all, to whatever Location a 3xx names, http or another host
    included. Declining makes the 3xx an HTTPError, which direct_call reports."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def door_opener(proxies=None):
    """The opener direct_call sends through: no redirects followed. `proxies`
    None uses the environment's proxy settings; {} uses none (the selftest's
    loopback stubs)."""
    handlers = [_NoRedirect()] + ([urllib.request.ProxyHandler(proxies)] if proxies is not None else [])
    return urllib.request.build_opener(*handlers)


def direct_call(tool, args, opener=None):
    """One coord MCP tool over coord's own remote door, POST $COORD_HTTP_URL/mcp,
    with a device JWT. The tool's body, or nss.SignalUnknown naming why not.
    The token travels in-process only (never on argv), only over https (or
    plain http to a loopback stub), and never to a redirect's Location."""
    tok, src = device_jwt()
    if tok is None:
        raise nss.SignalUnknown(f"{tool}: no unexpired device JWT ({src})")
    url = (os.environ.get("COORD_HTTP_URL") or COORD_URL_DEFAULT).strip().rstrip("/") + "/mcp"
    parts = urllib.parse.urlsplit(url)
    if parts.scheme != "https" and not (parts.scheme == "http" and parts.hostname in LOOPBACK):
        raise nss.SignalUnknown(f"{tool}: refusing to send a device JWT to {parts.scheme}://{parts.hostname}")
    frame = {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": args}}
    req = urllib.request.Request(url, method="POST", data=json.dumps(frame).encode(),
                                 headers={"Content-Type": "application/json", "Accept": "application/json",
                                          "Authorization": "Bearer " + tok})
    try:
        raw = (opener or door_opener()).open(req, timeout=nss.DOOR_TIMEOUT_S).read()
    except urllib.error.HTTPError as e:
        if 300 <= e.code < 400:
            raise nss.SignalUnknown(f"{tool}: coord /mcp answered a redirect (HTTP {e.code} to "
                                    f"{str(e.headers.get('Location'))[:80]}); not followed, so nothing was "
                                    "sent there") from None
        raise nss.SignalUnknown(f"{tool}: coord /mcp answered HTTP {e.code} ({e.read()[:120]!r})") from None
    except (OSError, ValueError) as e:
        raise nss.SignalUnknown(f"{tool}: coord /mcp {type(e).__name__}: {str(e)[:80]}") from None
    try:
        payload = json.loads(raw)
    except ValueError:
        raise nss.SignalUnknown(f"{tool}: coord /mcp answered a body that is not JSON") from None
    return mcp_door_body(tool, payload)


def mcp_door_body(tool, payload):
    """The tool's body out of coord /mcp's parsed JSON-RPC answer `payload`, or
    nss.SignalUnknown naming why not, carrying the tool's own error text uncut
    when it answered isError."""
    try:
        body = nss.unwrap_mcp_text(payload, door=tool)
    except nss.EnvelopeUnknown as e:
        # The detail carries the tool's own error text; the full str() spends its length on provenance.
        raise nss.SignalUnknown(f"{tool}: coord /mcp: {(e.detail or f'key {e.path} {e.state}')[:240]}",
                                tool_text=e.tool_text) from None
    if not isinstance(body, dict):
        raise nss.SignalUnknown(f"{tool}: body is not an object")
    return body


# coord's own slack past ended_at for a row's timestamps (OBSERVED_AT_SLACK_SECS).
MEASURED_SLACK_S = 300


def parse_rfc3339(value):
    """A timezone-aware datetime for an RFC 3339 string, else None."""
    if not isinstance(value, str) or not value:
        return None
    try:
        t = dt.datetime.fromisoformat(value.replace("Z", "+00:00"))
    except ValueError:
        return None
    return t if t.tzinfo else None


# coord refuses a pass naming a field it does not know (serde deny_unknown_fields)
# with {"error": REFUSED_BODY, "field": null | "rows[<i>]", "accepted_fields":
# [...], "detail": ...}. A field listed here may be dropped and the pass re-sent
# when such a refusal names it unknown: a field newer than the coord that reads
# it then costs only that field, not the pass. Each is one coord can store
# NULL (UNKNOWN), never one whose absence changes what the pass means.
REFUSED_BODY = "invalid_overlord_pass_body"
DROPPABLE_PASS_FIELDS = frozenset({"runner_started_at"})
DROPPABLE_ROW_FIELDS = frozenset({"nudge_measured_at"})
REFUSED_ROW_RE = re.compile(r"^rows\[(0|[1-9][0-9]*)\]$")


def droppable_refusal(err, doc):
    """("pass" | "rows", sorted fields) when `err` is coord's unknown-field
    refusal of `doc` and every field `doc` sends at the refused level that
    coord does not accept is droppable at that level; else None.

    Matched on coord's tested contract alone - `error`, `field` and the
    `accepted_fields` set difference - never on serde's `detail` wording: a
    coord that knows a field still names it in `accepted_fields` and in
    serde's "expected one of" text, so a substring match would fire on every
    refusal."""
    text = getattr(err, "tool_text", None)
    if not isinstance(text, str):
        return None
    try:
        body = json.loads(text)
    except ValueError:
        return None
    if not isinstance(body, dict) or body.get("error") != REFUSED_BODY or "field" not in body:
        return None
    accepted = body.get("accepted_fields")
    if not isinstance(accepted, list) or not all(isinstance(f, str) for f in accepted):
        return None
    field, rows = body["field"], doc.get("rows")
    if field is None:
        level, sent, droppable = "pass", set(doc), DROPPABLE_PASS_FIELDS
    else:
        m = REFUSED_ROW_RE.fullmatch(field) if isinstance(field, str) else None
        if m is None or not isinstance(rows, list) or int(m.group(1)) >= len(rows):
            return None
        level, droppable = "rows", DROPPABLE_ROW_FIELDS
        sent = set().union(*(r for r in rows if isinstance(r, dict)))
    unknown = sent - set(accepted)
    if not unknown or not unknown <= droppable:
        return None
    return level, sorted(unknown)


def without_fields(doc, level, fields):
    """`doc` with `fields` removed at `level` ("pass", or every row)."""
    if level == "pass":
        return {k: v for k, v in doc.items() if k not in fields}
    return dict(doc, rows=[{k: v for k, v in r.items() if k not in fields} if isinstance(r, dict) else r
                           for r in doc["rows"]])


def record_pass(doc, proxy=None, direct=None):
    """Write the pass, then read it back by pass_id over the door that wrote it.
    Returns the one line to print. `proxy` is the session's own door
    (nss.coord_call), `direct` coord's /mcp door; both are injectable for the
    selftest. Raises only what a door raises that is not nss.SignalUnknown.

    A refusal droppable_refusal() accepts is re-sent without the refused
    fields, at most once per level (serde names only the first unknown field,
    and coord checks the pass and its rows separately, both before any write),
    and the read-back is compared with the document actually sent."""
    proxy, direct = proxy or nss.coord_call, direct or direct_call
    pid, n = doc["pass_id"], len(doc["rows"])
    size = len(json.dumps(doc, separators=(",", ":")))
    call, via = proxy, ""
    if size > PROXY_ARG_MAX:
        call, via = direct, f" over coord's /mcp door (the pass is {size} bytes, more than the session door carries)"
    sent, stripped = doc, {}

    def write(door):
        nonlocal sent
        while True:
            try:
                return door(WRITE_TOOL, sent)
            except nss.SignalUnknown as e:
                drop = droppable_refusal(e, sent)
                if drop is None or drop[0] in stripped:
                    raise
                stripped[drop[0]] = drop[1]
                sent = without_fields(sent, *drop)

    def note():
        names = stripped.get("pass", []) + [f"rows[].{f}" for f in stripped.get("rows", [])]
        return f" (sent without {', '.join(names)}: not in coord's accepted_fields)" if names else ""
    try:
        try:
            answer = write(call)
        except nss.SignalUnknown as e:
            if call is direct or not door_never_carried(e):
                kept = "" if call is direct else " (not re-sent: the door may have carried it)"
                return f"ledger UNKNOWN: {e}{kept}{note()}"
            why = getattr(e, "door_verdict", None) or str(e)
            call, via = direct, f" over coord's /mcp door (the session door did not carry it: {why[:120]})"
            answer = write(call)
        if answer.get("ok") is not True or answer.get("pass_id") != pid:
            return f"ledger UNKNOWN: {WRITE_TOOL} answered {json.dumps(answer)[:160]}{via}{note()}"
        back = call(READ_TOOL, {"pass_id": pid})
    except nss.SignalUnknown as e:
        return f"ledger UNKNOWN: {e}{via}{note()}"
    via += note()
    stored = back.get("pass") if isinstance(back.get("pass"), dict) else {}
    if stored.get("row_count") != n:
        return (f"ledger UNKNOWN: pass {pid} was written, but its read-back holds row_count="
                f"{stored.get('row_count')!r}, not {n}{via}")
    # Every comparison below is against `sent`: a field stripped above was
    # never sent, so its absence from the read-back is not a loss.
    started = parse_rfc3339(sent.get("runner_started_at"))
    if started is not None and parse_rfc3339(stored.get("runner_started_at")) != started:
        return (f"ledger UNKNOWN: pass {pid} was written, but its read-back holds runner_started_at="
                f"{stored.get('runner_started_at')!r}, not {sent['runner_started_at']}{via}")
    # The same for each row's measured prompt: a coord that accepts the key but
    # does not store it would otherwise read back as recorded.
    lost = measured_not_stored(sent["rows"], stored.get("rows"))
    if lost and not isinstance(stored.get("rows"), list):
        return (f"ledger UNKNOWN: pass {pid} was written, but its read-back carries no rows list, "
                f"so the nudge_measured_at of {len(lost)} row(s) is unconfirmed{via}")
    if lost:
        return (f"ledger UNKNOWN: pass {pid} was written, but its read-back holds no matching "
                f"nudge_measured_at for {len(lost)} row(s) that sent one (first: {lost[0]}){via}")
    return f"ledger: recorded pass {pid} ({n} rows, read back){via}"


def measured_not_stored(sent_rows, stored_rows):
    """The terminal ids whose sent nudge_measured_at the read-back does not
    hold. An unreadable row list counts every sent value as not stored."""
    def key(r):  # coord stores text fields trimmed
        tid = r.get("terminal_id")
        return tid.strip() if isinstance(tid, str) else tid
    want = {key(r): parse_rfc3339(r.get("nudge_measured_at")) for r in sent_rows}
    want = {tid: at for tid, at in want.items() if at is not None}
    if not want:
        return []
    got = {}
    if isinstance(stored_rows, list):
        got = {key(r): parse_rfc3339(r.get("nudge_measured_at"))
               for r in stored_rows if isinstance(r, dict)}
    return [str(tid) for tid, at in want.items() if got.get(tid) != at]


class PassRecorder:
    """What one run records: begun at argument parse, fed by each step, written
    once main() has its exit code. main() calls it; run() finishes it."""

    def __init__(self):
        self.doc = None
        self.res = None
        self.build_before = self.screened_build = None
        self.start_before = self.screened_start = None
        self.events = []  # ("rows", step, [acted rows]) or ("file", step, path), in the order the steps ran
        self.steps = {}
        self.lock = None
        self.tmpdir = None

    def begin(self, a, skip, lock_dir=None):
        """Mint the pass and, under --act, take the runner's pass lock. Returns
        an exit code when the run must stop (2 bad --port, 3 lock unopenable,
        4 BUSY), else None."""
        port = runner_port()
        if port is None:
            given = f"--port {a.port!r}" if a.port else \
                f"$QONTINUI_RUNNER_API_PORT={os.environ.get('QONTINUI_RUNNER_API_PORT')!r}"
            print(f"the runner port must be a number from 1 to 65535; {given} is not", file=sys.stderr)
            return 2
        started = dt.datetime.now(dt.timezone.utc)
        only = [o for o in a.only.split(",") if o]
        self.doc = {"pass_id": str(uuid.uuid4()), "runner_port": port, "scope": "filtered" if only or a.tab else "full",
                    "filter": {"only": only, "tab": list(a.tab)}, "mode": "act" if a.act else "report",
                    "skipped_steps": sorted(skip), "started_at": rfc3339(started)}
        if not a.act:
            return None
        path = lock_path(port, lock_dir)
        try:
            self.lock, held = take_lock(path, {"pid": os.getpid(), "started_at": self.doc["started_at"],
                                               "pass_id": self.doc["pass_id"]})
        except OSError as e:
            print(f"UNKNOWN: --act refused - the pass lock {path} could not be taken ({e})", file=sys.stderr)
            return 3
        if self.lock is None:
            print(f"BUSY: another --act pass holds {path} (holder: {held}; the holder writes that line just "
                  "after it takes the lock, so for a moment it can still name the previous holder); "
                  "nothing was triaged", file=sys.stderr)
            return LOCK_BUSY
        return None

    def screening(self):
        """Call before the screen: see screened()."""
        self.build_before = runner_build()
        self.start_before = runner_started()

    def screened(self, res):
        """The flow metrics compare a pass's build across passes to tell a close
        from a restart, so the build recorded is the one the rows were screened
        on: read on both sides of the screen, and None (unknown) when a restart
        moved it during the screen or a read failed."""
        self.res = res
        after = runner_build()
        self.screened_build = after if after == self.build_before else None
        # The same rule for the runner PROCESS: a restart that keeps the build
        # is still a restart, and only a start read on both sides tells.
        self.screened_start = same_runner_start(self.start_before, runner_started())

    def step(self, name, **facts):
        self.steps.setdefault(name, {}).update(facts)

    def rows_out(self, step):
        """--rows-out PATH for a helper this step runs; the file is merged at the end."""
        if self.tmpdir is None:
            self.tmpdir = tempfile.mkdtemp(prefix="triage-pass-")
        path = os.path.join(self.tmpdir, f"{len(self.events)}-{step}.jsonl")
        self.events.append(("file", step, path))
        return ["--rows-out", path]

    def handed_off(self, targets, outcomes):
        """The limit step's rows, from the outcome hand_off_limited and its
        aftercare recorded per row; a row with none recorded is unknown."""
        self.events.append(("rows", "limit", [
            dict({"terminal_id": r["terminalId"], "action": "limit_handoff",
                  "action_outcome": outcomes.get(r["terminalId"], "unknown")},
                 **({"detail": LIMIT_DETAIL[r["terminalId"]]} if r["terminalId"] in LIMIT_DETAIL else {}))
            for r in targets]))

    def named(self, targets, named, typed, outcomes=None):
        """The name step's rows. `typed` is what submit() recorded during the
        step ({terminal id: "sent" | "refused"}): done for a title read back,
        skipped for a row never typed into (held by name_hold, or by its
        re-screen), failed for a POST the runner refused, sent_unconfirmed for
        a prompt typed whose title did not read back. `outcomes` holds the
        outcomes the poll settled itself (name_sessions), which win."""
        outcomes = outcomes or {}
        rows = []
        for r in targets:
            tid = r["terminalId"]
            outcome = outcomes.get(tid) or ("done" if tid in named else "skipped" if tid not in typed
                       else "failed" if typed[tid] == "refused" else "sent_unconfirmed")
            rows.append({"terminal_id": tid, "action": "name", "action_outcome": outcome})
        self.events.append(("rows", "name", rows))

    def build(self, code, now=None, build=None, versions=None, started=None):
        """The pass document for coord. `now`, `build`, `versions` and `started`
        are injectable so the selftest builds without the clock, runner or git."""
        events, bad = [], 0
        for kind, _step, item in self.events:
            if kind == "file":
                got, n_bad = read_rows_file(item)
                events += got
                bad += n_bad
            else:
                events += item
        observed = self.doc["started_at"]
        rows = [pass_row(r, observed) for r in self.res]
        dropped = apply_events(rows, events) + bad
        histogram = {}
        for r in self.res:
            histogram[r["verdict"]] = histogram.get(r["verdict"], 0) + 1
        counts = step_tallies(self.steps, events)
        if dropped:
            counts["ledger"] = {"rows_dropped": dropped}
        build = self.screened_build if build is None else build
        started = self.screened_start if started is None else started
        ended = now or dt.datetime.now(dt.timezone.utc)
        # coord refuses the WHOLE pass when one row's nudge_measured_at is later
        # than ended_at plus its 5-minute slack, so a future-dated transcript
        # stamp (a clock step) drops only that row's value, never the pass.
        limit = ended + dt.timedelta(seconds=MEASURED_SLACK_S)
        for row in rows:
            at = parse_rfc3339(row.get("nudge_measured_at"))
            if at is not None and at > limit:
                del row["nudge_measured_at"]
        # Sent only when known, for the same reason as a row's nudge_measured_at.
        # A field added here (or to pass_row) that a deployed coord may not know
        # yet belongs in DROPPABLE_PASS_FIELDS / DROPPABLE_ROW_FIELDS, or every
        # pass that coord reads is refused whole until it is deployed.
        known = {"runner_started_at": rfc3339(started)} if started else {}
        return dict(self.doc, **known, runner_build=build,
                    ended_at=rfc3339(ended), exit_code=code,
                    step_counts=counts, verdict_histogram=histogram,
                    overlord_versions=overlord_versions(build) if versions is None else versions, rows=rows)

    def finish(self, code, writer=None):
        """Write the pass and print the ledger line. Never raises (an interrupt
        included), never changes the exit code, and releases the lock."""
        try:
            if self.doc is None:
                return
            if self.res is None:
                _say(f"\nledger: no pass recorded - nothing was screened (exit {code})")
                return
            _say("\n" + (writer or record_pass)(self.build(code)))
        except KeyboardInterrupt:
            _say("\nledger UNKNOWN: interrupted")
        except Exception as e:  # the ledger must never take the run down with it
            _say(f"\nledger UNKNOWN: {type(e).__name__}: {str(e)[:160]}")
        finally:
            self.release()

    def release(self):
        if self.lock is not None:
            release_lock(self.lock)
            self.lock = None
        if self.tmpdir is not None:
            shutil.rmtree(self.tmpdir, ignore_errors=True)
            self.tmpdir = None


def _say(line):
    """print() for the ledger: a closed stdout (BrokenPipeError) or an
    interrupt mid-print must not end the run either."""
    try:
        print(line, flush=True)
    except (OSError, ValueError, KeyboardInterrupt):
        pass


PASS = PassRecorder()


def run(main_fn=main, recorder=None, writer=None, argv=None):
    """main(), then the pass ledger: under --selftest the ledger's own tests
    run after main()'s; otherwise the recorder writes the pass. The exit code
    is main()'s, whatever the ledger did. When main() itself raises, the lock
    and the rows-out files are released before the error propagates."""
    argv = sys.argv[1:] if argv is None else argv
    recorder = PASS if recorder is None else recorder
    try:
        code = main_fn()
    except BaseException:
        recorder.release()
        raise
    if "--selftest" in argv:
        return 1 if ledger_selftest() or code else 0
    recorder.finish(code, writer)
    return code


# ---------------------------------------------------------------- ledger selftest
LOCK_CHILD = (
    "import importlib.util, os, sys\n"
    "spec = importlib.util.spec_from_file_location('ts', sys.argv[1])\n"
    "m = importlib.util.module_from_spec(spec)\n"
    "spec.loader.exec_module(m)\n"
    "fd, held = m.take_lock(sys.argv[2], {'pid': os.getpid(), 'started_at': 'selftest', 'pass_id': 'child'})\n"
    "print('held' if fd is not None else 'busy: ' + held, flush=True)\n"
    "sys.stdin.read()\n")


def _fake_jwt(exp):
    def part(obj):
        return base64.urlsafe_b64encode(json.dumps(obj).encode()).decode().rstrip("=")
    return f"{part({'alg': 'none'})}.{part({'exp': exp})}.sig"


def ledger_selftest():
    """The row builder, the pass lock, the failed-write path and the door
    fallback. Reads nothing live and types nothing."""
    import contextlib
    import io
    globals()["runner_build"] = lambda: None  # the process exits after this selftest
    globals()["runner_started"] = lambda: None
    bad = []
    sid = "0f2a1b3c-4d5e-4f60-8a7b-9c0d1e2f3a4b"
    res = [
        {"terminalId": "t-stop", "verdict": "STOPPED", "screen": "ACTIVE", "reasons": ["a", "b", "c", "d"],
         "name": "n" * 300, "tab": "infra", "account": "acct1", "claudeSessionId": sid, "finishedAt": None},
        {"terminalId": "t-fin", "verdict": "FINISHED", "screen": "FINISHED", "reasons": ["marker"],
         "name": "done one", "tab": "web", "account": "?", "claudeSessionId": "not-a-uuid",
         "finishedAt": 1761270000000},
        {"terminalId": "t-held", "verdict": "HELD", "screen": "REVIVED", "reasons": [], "name": "",
         "tab": "web", "account": "acct2", "claudeSessionId": None, "finishedAt": 1761270000000},
    ]
    row = pass_row(res[0], "2026-10-24T00:00:00.000Z")
    want = {"terminal_id": "t-stop", "claude_session_id": sid, "session_name": "n" * TEXT_MAX, "tab": "infra",
            "account": "acct1", "screen_verdict": "ACTIVE", "verdict": "STOPPED", "reason_codes": [],
            "state_since_ms": None, "progress_since_nudge": None,
            "action": "none", "action_outcome": None,
            "detail": {"reasons": ["a", "b", "c"]}, "observed_at": "2026-10-24T00:00:00.000Z"}
    if row != want:
        bad.append(f"pass_row(STOPPED) = {row}")
    for given, want_progress in [(True, True), (False, False), (None, None), ("yes", None)]:
        got = pass_row(dict(res[0], progress_since_nudge=given), "x")["progress_since_nudge"]
        if got is not want_progress:
            bad.append(f"pass_row(progress_since_nudge={given!r}) = {got!r}")
    # The measured prompt rides only beside a measurement, as RFC 3339.
    for given, at, want_at in [(True, 1761270000000, "2025-10-24T01:40:00.000Z"),
                               (False, 1761270000000, "2025-10-24T01:40:00.000Z"),
                               (None, 1761270000000, None), (True, None, None), (True, True, None),
                               (True, 1761270000000.5, "2025-10-24T01:40:00.000Z"),
                               (True, 0, None), (True, float("nan"), None), (True, "1761270000000", None)]:
        got = pass_row(dict(res[0], progress_since_nudge=given, nudge_measured_at=at), "x").get("nudge_measured_at")
        if got != want_at:
            bad.append(f"pass_row(progress={given!r}, nudge_measured_at={at!r}) = {got!r}, want {want_at!r}")
    fin, held = pass_row(res[1], "x"), pass_row(res[2], "x")
    if (fin["claude_session_id"], fin["account"], fin["state_since_ms"]) != (None, None, 1761270000000):
        bad.append(f"pass_row(FINISHED) = {fin}")
    if (held["state_since_ms"], held["session_name"]) != (None, None):
        bad.append(f"pass_row(HELD) keeps finishedAt or an empty name: {held}")
    # state_since_ms against coord's finish time: (row overrides, want).
    marker, coord_at = 1761270000000, 1761280000000
    since_cases = [
        ({"sessionStatus": "finished", "sessionStatusSince": coord_at}, coord_at),  # newer than the marker: coord's
        ({"sessionStatus": "finished", "sessionStatusSince": marker - 5}, marker - 5),  # older: still coord's
        ({"sessionStatus": "finished", "sessionStatusSince": coord_at, "finishedAt": None}, coord_at),  # coord-only
        ({"sessionStatus": "working", "sessionStatusSince": coord_at}, marker),  # it dates `working`, not the finish
        ({"sessionStatus": "working", "sessionStatusSince": coord_at, "finishedAt": None}, None),
        ({"sessionStatus": "finished"}, marker),  # a runner build serving no time
        ({"sessionStatus": "finished", "sessionStatusSince": None, "finishedAt": None}, None),
        ({"sessionStatus": "finished", "sessionStatusSince": 7}, marker),  # status_since reads it as UNKNOWN
        ({"sessionStatus": "finished", "sessionStatusSince": True, "finishedAt": None}, None),
        ({"sessionStatus": "finished", "sessionStatusSince": int(time.time() * 1000) + 60000}, marker),  # ahead: skew
        ({"sessionStatus": None, "sessionStatusSince": None, "verdict": "EXITED-FINISHED"}, marker),  # its live shape
        ({"sessionStatus": "finished", "sessionStatusSince": coord_at, "verdict": "HELD"}, None),  # not in SINCE_FINISHED
        ({"sessionStatus": "finished", "sessionStatusSince": coord_at, "verdict": "REVIVED"}, None),
    ]
    for over, want_since in since_cases:
        got_since = pass_row(dict(res[1], **over), "x")["state_since_ms"]
        if got_since != want_since:
            bad.append(f"pass_row state_since_ms over {over} = {got_since}, want {want_since}")
    # The codes the reasons carry, in coord's grammar, under its cap; the prose unchanged.
    many = [cfs.coded(f"busy.c{i}", f"cause {i}") for i in range(REASON_CODES_MAX + 2)]
    code_cases = [
        (["plain"], []),
        ([cfs.coded("held.no_progress", "held 4h"), "a note", cfs.coded("active.no_marker", "m")],
         ["held.no_progress", "active.no_marker"]),
        ([cfs.coded("Bad Code", "x"), cfs.coded("held.ok\n", "y"), cfs.coded("z" * (TEXT_MAX + 1), "w"),
          cfs.coded("held.ok", "v")], ["held.ok"]),
        (many, [f"busy.c{i}" for i in range(REASON_CODES_MAX)]),
    ]
    for reasons, want_codes in code_cases:
        got = pass_row(dict(res[0], reasons=reasons), "x")
        if got["reason_codes"] != want_codes or got["detail"]["reasons"] != [str(x)[:REASON_CHARS] for x in reasons[:REASONS_MAX]]:
            bad.append(f"pass_row(reasons={reasons[:3]}) = {got['reason_codes']} {got['detail']}, want {want_codes[:3]}")
    # From the close screen's row through the nudge screen into the ledger row: a
    # step that rebuilt the reasons as plain strings would send every row with no codes.
    stubs = {"terminals": lambda: [{"id": "t-busy"}, {"id": "t-active"}], "page_names": dict, "proc_table": dict,
             "open_rows": lambda: {"t-busy": {"claudeSessionId": sid}, "t-active": {"claudeSessionId": sid}},
             "readiness": lambda: ({}, None),
             "screen_one": lambda t, *a: ("BUSY", [cfs.coded("busy.idle_floor", "idle")]) if t["id"] == "t-busy"
             else ("ACTIVE", [cfs.coded("active.no_marker", "none"), "a note"]),
             "transcript_facts": lambda row: {"last_prompt": 5, "last_prompt_text": "fix it", "task_prompts": 1, "final_text": "ok",
                                              "last_asst": 6, "work_tools_since_nudge": 0, "nudge_streak": 0}}
    saved = {k: getattr(cfs, k) for k in stubs}
    try:
        for k, v in stubs.items():
            setattr(cfs, k, v)
        through = {r["terminal_id"]: r for r in (pass_row(r, "x") for r in nss.screen(15, [], 48, False, False, False)[0])}
    finally:
        for k, v in saved.items():
            setattr(cfs, k, v)
    if (through["t-busy"]["verdict"], through["t-busy"]["reason_codes"]) != ("BUSY", ["busy.idle_floor"]) or \
            (through["t-active"]["verdict"], through["t-active"]["reason_codes"]) != ("STOPPED", ["active.no_marker"]):
        bad.append(f"screen to ledger row lost the codes: {through}")

    # The recorder over those screens: the last acting step names a row's action.
    rec = PassRecorder()
    ns = argparse.Namespace(act=False, only="t-st,t-fi", tab=[], port=None)
    if rec.begin(ns, {"layout"}) is not None:
        bad.append("begin() in report mode refused")
    rec.screened(res)
    try:
        rec.step("close", candidates=1)
        args = rec.rows_out("close")
        # The helpers' own writer, so the format they emit is the one this reads.
        cfs.append_rows_out(args[1], {"terminal_id": "t-fin", "action": "close", "action_outcome": "done",
                                      "detail": {"message": "DELETE sent"}})
        with open(args[1], "a", encoding="utf-8") as f:
            f.write("not json\n")
        rec.named([res[0]], ["t-stop"], {"t-stop": "sent"})
        rec.handed_off([res[2]], {})
        args = rec.rows_out("nudge")
        with open(args[1], "w", encoding="utf-8") as f:
            f.write(json.dumps({"terminal_id": "t-stop", "action": "nudge", "action_outcome": "sent_unconfirmed",
                                "detail": {"sent": True}}) + "\n")
            f.write(json.dumps({"terminal_id": "t-gone", "action": "nudge", "action_outcome": "done"}) + "\n")
            f.write(json.dumps({"terminal_id": "t-stop", "action": "poke", "action_outcome": "done"}) + "\n")
        when = dt.datetime(2026, 10, 24, 1, 2, 3, tzinfo=dt.timezone.utc)
        doc = rec.build(1, now=when, build="abc123", versions={"triage-sessions.py": "f00"})
        by = {r["terminal_id"]: r for r in doc["rows"]}
        checks = [
            (doc["scope"], "filtered"), (doc["filter"], {"only": ["t-st", "t-fi"], "tab": []}),
            (doc["mode"], "report"), (doc["skipped_steps"], ["layout"]), (doc["exit_code"], 1),
            (doc["ended_at"], "2026-10-24T01:02:03.000Z"), (doc["runner_build"], "abc123"),
            (doc["verdict_histogram"], {"STOPPED": 1, "FINISHED": 1, "HELD": 1}),
            ((by["t-stop"]["action"], by["t-stop"]["action_outcome"]), ("nudge", "sent_unconfirmed")),
            (sorted(by["t-stop"]["detail"]), ["nudge", "reasons"]),
            ((by["t-fin"]["action"], by["t-fin"]["action_outcome"]), ("close", "done")),
            ((by["t-held"]["action"], by["t-held"]["action_outcome"]), ("limit_handoff", "unknown")),
            (doc["step_counts"]["close"], {"candidates": 1, "done": 1}),
            # t-gone counts: the helper acted on it, though no screened row carries it.
            (doc["step_counts"]["nudge"], {"sent_unconfirmed": 1, "done": 1}),
            (doc["step_counts"]["name"], {"done": 1}),
            (doc["step_counts"]["ledger"], {"rows_dropped": 3}),  # the bad line, t-gone, the unknown action
            (len(doc["rows"]), 3),
        ]
        # The build recorded is the one the rows were screened on, even when a
        # restart moved the runner before the pass was written; a restart during
        # the screen, or a failed read, leaves it unknown.
        real_build = runner_build
        try:
            for before, after, want_build in [("a", "a", "a"), ("a", "b", None), (None, "a", None), ("a", None, None)]:
                globals()["runner_build"] = lambda v=before: v
                rec.screening()
                globals()["runner_build"] = lambda v=after: v
                rec.screened(res)
                globals()["runner_build"] = lambda: "at-end"
                checks.append((rec.build(1, now=when, versions={})["runner_build"], want_build))
        finally:
            globals()["runner_build"] = real_build
        # The runner start follows the build's rule: read on both sides of the
        # screen, kept within the tolerance, else unknown.
        real_started = runner_started
        t0 = dt.datetime(2026, 10, 24, 0, 0, 0, tzinfo=dt.timezone.utc)
        near = t0 + dt.timedelta(seconds=RUNNER_START_TOLERANCE_S)
        far = t0 + dt.timedelta(seconds=RUNNER_START_TOLERANCE_S + 1)
        try:
            for before, after, want in [(t0, t0, "2026-10-24T00:00:00.000Z"), (t0, near, "2026-10-24T00:00:00.000Z"),
                                        (t0, far, None), (None, t0, None), (t0, None, None)]:
                globals()["runner_started"] = lambda v=before: v
                rec.screening()
                globals()["runner_started"] = lambda v=after: v
                rec.screened(res)
                globals()["runner_started"] = lambda: far
                checks.append((rec.build(1, now=when, versions={}).get("runner_started_at"), want))
        finally:
            globals()["runner_started"] = real_started
        # A row's nudge_measured_at within ended_at + 5 min is sent; one past it
        # is dropped from that row alone (coord would refuse the whole pass).
        saved_res = rec.res
        try:
            end_ms = int(when.timestamp() * 1000)
            rec.res = [dict(res[0], progress_since_nudge=True, nudge_measured_at=end_ms + 300_000),
                       dict(res[0], terminalId="t-late", progress_since_nudge=True,
                            nudge_measured_at=end_ms + 301_000)]
            got = {r["terminal_id"]: r.get("nudge_measured_at")
                   for r in rec.build(1, now=when, versions={})["rows"]}
            checks.append((got, {res[0]["terminalId"]: "2026-10-24T01:07:03.000Z", "t-late": None}))
        finally:
            rec.res = saved_res
        for got, exp in checks:
            if got != exp:
                bad.append(f"build(): {got!r}, want {exp!r}")
        if not all((r["action"] == "none") == (r["action_outcome"] is None) for r in doc["rows"]):
            bad.append("build(): a row breaks (action = 'none') = (action_outcome IS NULL)")
    finally:
        rec.release()

    # The --act lock: refused with 4 while a live child holds it, free once the child exits.
    lock_dir = tempfile.mkdtemp(prefix="triage-lock-")
    try:
        act = argparse.Namespace(act=True, only="", tab=[], port=None)
        port = runner_port()
        # -B: the child imports this file as a module, which must not leave a __pycache__ in the skill tree.
        child = subprocess.Popen([sys.executable, "-B", "-c", LOCK_CHILD, os.path.abspath(__file__),
                                  lock_path(port, lock_dir)],
                                 stdin=subprocess.PIPE, stdout=subprocess.PIPE, encoding="utf-8", errors="replace")
        try:
            first = child.stdout.readline().strip()
            if first != "held":
                bad.append(f"lock child did not take the lock: {first!r}")
            err = io.StringIO()
            busy = PassRecorder()
            with contextlib.redirect_stderr(err):
                got = busy.begin(act, set(), lock_dir=lock_dir)
            if got != LOCK_BUSY or f"pid {child.pid}" not in err.getvalue():
                bad.append(f"begin() under a held lock = {got!r}, printed {err.getvalue()!r}")
            busy.release()
        finally:
            child.stdin.close()
            child.wait(timeout=30)
        free = PassRecorder()
        got = free.begin(act, set(), lock_dir=lock_dir)
        if got is not None or free.lock is None:
            bad.append(f"begin() after the holder exited = {got!r}")
        free.release()
    finally:
        shutil.rmtree(lock_dir, ignore_errors=True)

    # A failed write prints ledger UNKNOWN and leaves the exit code alone; so
    # does an interrupt, and a stdout that is gone.
    def boom(_doc):
        raise RuntimeError("selftest writer failed")

    def interrupt(_doc):
        raise KeyboardInterrupt
    writers = ((boom, 1, "ledger UNKNOWN: RuntimeError"), (lambda _doc: "ledger UNKNOWN: door down", 0, "door down"),
               (interrupt, 1, "ledger UNKNOWN: interrupted"))
    for writer, code, want_text in writers:
        r2 = PassRecorder()
        r2.begin(argparse.Namespace(act=False, only="", tab=[], port=None), set())
        r2.screened(res)
        r2.build = lambda c, _r=r2: {"pass_id": "p", "rows": []}
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            got = run(main_fn=lambda c=code: c, recorder=r2, writer=writer, argv=[])
        if got != code or want_text not in out.getvalue():
            bad.append(f"run() with a failing writer = {got!r} (want {code}), printed {out.getvalue()!r}")

    class GoneStdout(io.StringIO):
        def write(self, _s):
            raise BrokenPipeError
    with contextlib.redirect_stdout(GoneStdout()):
        try:
            _say("ledger: x")
        except BaseException as e:
            bad.append(f"_say() on a closed stdout raised {e!r}")

    # A main() that raises still releases the rows-out files and the lock.
    r3 = PassRecorder()
    r3.begin(argparse.Namespace(act=False, only="", tab=[], port=None), set())
    out_dir = os.path.dirname(r3.rows_out("close")[1])

    def crash():
        raise RuntimeError("selftest main crashed")
    try:
        run(main_fn=crash, recorder=r3, argv=[])
        bad.append("run() swallowed main()'s exception")
    except RuntimeError:
        pass
    if os.path.isdir(out_dir) or r3.tmpdir is not None:
        bad.append(f"run() left {out_dir} behind after main() raised")

    # A report pass takes no lock: nothing is created in the lock directory.
    lock_dir = tempfile.mkdtemp(prefix="triage-lock-")
    try:
        r4 = PassRecorder()
        if r4.begin(argparse.Namespace(act=False, only="", tab=[], port=None), set(), lock_dir=lock_dir) is not None \
                or os.listdir(lock_dir) or r4.lock is not None:
            bad.append(f"a report pass touched the lock directory: {os.listdir(lock_dir)}")
        r4.release()
    finally:
        shutil.rmtree(lock_dir, ignore_errors=True)

    bad += outcome_selftest()

    # The door fallback: only a verdict that proves coord never saw the call goes to /mcp.
    doc = {"pass_id": "p-1", "rows": [{}, {}]}

    def door(name, fail_write=None, rows=2, log=None):
        def call(tool, args):
            log.append((name, tool))
            if tool == WRITE_TOOL and fail_write:
                raise nss.SignalUnknown(*fail_write)
            if tool == WRITE_TOOL:
                return {"ok": True, "pass_id": args["pass_id"], "row_count": len(args["rows"]), "replayed": False}
            return {"ok": True, "pass": {"pass_id": args["pass_id"], "row_count": rows}}
        return call

    def verdict(line):  # what nss.coord_call raises: the cut excerpt, and the door's whole verdict line
        return f"{WRITE_TOOL}: door exit 1 ({line[:80]})", line
    direct_log = [("proxy", WRITE_TOOL), ("direct", WRITE_TOOL), ("direct", READ_TOOL)]
    sent_on = "ledger: recorded pass p-1 (2 rows, read back) over coord's /mcp door"
    carried = [  # the door's whole verdict line: re-sent over /mcp
        ("coord-revive: call -> METHOD_NOT_ALLOWED (cause=drift remedy=if coord lists coord_overlord_pass_record) "
         "(door http://127.0.0.1:9876/coord-mcp from /w/.mcp.json; the call was NOT carried)"),
        "coord-revive: call -> CONNECT_REFUSED (dead port - no listener) (door http://127.0.0.1:9876/coord-mcp)",
        "coord-revive: call -> CREDENTIAL_REFRESHING (retry-safe - HTTP 503) (door http://127.0.0.1:9876/x)",
        ("coord-revive: call -> COORD_MCP_PROXY_UNAUTHORIZED (the forwarder at http://127.0.0.1:9876/coord-mcp "
         "rejected the nonce in /w/.mcp.json; HTTP 401)."),
        "coord-revive: call -> RUNNER_CREDENTIAL_EXPIRED (the forwarder at http://127.0.0.1:9876/x answered 401)",
        "coord-revive: call -> NO_PROXY_CONFIG (no proxy-shaped coord-mcp .mcp.json with a key ...)",
    ]
    fallback = [(None, 2, "ledger: recorded pass p-1 (2 rows, read back)", [("proxy", WRITE_TOOL), ("proxy", READ_TOOL)])]
    fallback += [(verdict(v), 2, sent_on, direct_log) for v in carried]
    fallback += [
        ((NO_DOOR + ", or no Git Bash to run it",), 2, "ledger: recorded pass p-1", direct_log),
        # Coord answered, or may have: never re-sent.
        (verdict("coord-revive: call -> RPC_ERROR (the tool answered with a JSON-RPC error - printed above)"), 2,
         "ledger UNKNOWN: ", [("proxy", WRITE_TOOL)]),
        (verdict("coord-revive: call -> TIMEOUT (75s - the request was abandoned client-side)"), 2,
         "ledger UNKNOWN: ", [("proxy", WRITE_TOOL)]),
        ((f"{WRITE_TOOL}: TimeoutExpired",), 2, "ledger UNKNOWN: ", [("proxy", WRITE_TOOL)]),
        # The verdict word in the cut excerpt alone, with no whole verdict line, is not enough.
        ((f"{WRITE_TOOL}: door exit 1 (coord-revive: call -> METHOD_NOT_ALLOWED (cause=drift)",), 2,
         "ledger UNKNOWN: ", [("proxy", WRITE_TOOL)]),
        (None, 1, "ledger UNKNOWN: pass p-1 was written, but its read-back holds row_count=1, not 2",
         [("proxy", WRITE_TOOL), ("proxy", READ_TOOL)]),
    ]
    for fail, rows, want_line, want_log in fallback:
        log = []
        line = record_pass(doc, proxy=door("proxy", fail, rows, log), direct=door("direct", None, rows, log))
        if not line.startswith(want_line) or log != want_log:
            bad.append(f"record_pass(proxy fails {str(fail)[:60]!r}) = {line!r} via {log}")
    log = []
    big = {"pass_id": "p-2", "rows": [{"x": "y" * PROXY_ARG_MAX}]}
    line = record_pass(big, proxy=door("proxy", None, 1, log), direct=door("direct", None, 1, log))
    if log != [("direct", WRITE_TOOL), ("direct", READ_TOOL)] or "over coord's /mcp door" not in line:
        bad.append(f"record_pass(oversize) = {line!r} via {log}")

    # The read-back observes runner_started_at, not only row_count.
    start = "2026-11-14T10:00:00.000Z"
    new_doc = {"pass_id": "p-3", "runner_started_at": start,
               "rows": [{"terminal_id": "t-a", "nudge_measured_at": start}, {"terminal_id": "t-b"}]}
    stored_ok = [{"terminal_id": "t-a", "nudge_measured_at": start}, {"terminal_id": "t-b", "nudge_measured_at": None}]

    def new_coord(served, rows=stored_ok):
        def call(tool, args):
            if tool == WRITE_TOOL:
                return {"ok": True, "pass_id": args["pass_id"]}
            return {"ok": True, "pass": {"pass_id": "p-3", "row_count": 2, "runner_started_at": served,
                                         "rows": rows}}
        return call
    for served, ok in ((start, True), ("2026-11-14T10:00:00+00:00", True), (None, False),
                       ("2026-11-14T10:00:05Z", False)):
        line = record_pass(dict(new_doc), proxy=new_coord(served))
        if line.startswith("ledger: recorded") != ok:
            bad.append(f"record_pass(read-back runner_started_at={served!r}) = {line!r}, want ok={ok}")
    # ...and each row's nudge_measured_at: a row that sent one must hold it.
    for rows, ok in ((stored_ok, True),
                     ([{"terminal_id": "t-a", "nudge_measured_at": "2026-11-14T10:00:00+00:00"}, {"terminal_id": "t-b"}], True),
                     ([{"terminal_id": "t-a", "nudge_measured_at": None}, {"terminal_id": "t-b"}], False),
                     ([{"terminal_id": "t-a", "nudge_measured_at": "2026-11-14T10:00:01Z"}], False),
                     ([{"terminal_id": "t-b"}], False), (None, False),
                     ([{"terminal_id": " t-a ", "nudge_measured_at": start}], True)):
        line = record_pass(dict(new_doc), proxy=new_coord(start, rows))
        if line.startswith("ledger: recorded") != ok:
            bad.append(f"record_pass(read-back rows={rows!r}) = {line!r}, want ok={ok}")
    # A pass that sent no measured prompt needs none back, whatever the rows read.
    line = record_pass(dict(new_doc, rows=[{"terminal_id": "t-b"}, {"terminal_id": "t-c"}]),
                       proxy=new_coord(start, None))
    if not line.startswith("ledger: recorded"):
        bad.append(f"record_pass(no measured prompt, no rows read back) = {line!r}")

    # At most one re-send per level, even when a level has more than one
    # droppable field and a coord's refusals keep naming a new one.
    saved_droppable = DROPPABLE_PASS_FIELDS
    try:
        globals()["DROPPABLE_PASS_FIELDS"] = frozenset({"runner_started_at", "runner_build"})
        writes = []

        def shifting(tool, args):
            if tool != WRITE_TOOL:
                return {"ok": True, "pass": {"pass_id": "p-4", "row_count": 0, "rows": []}}
            writes.append(sorted(args))
            missing = ["runner_started_at", "runner_build", "runner_port"][len(writes) - 1]
            raise nss.SignalUnknown("refused", tool_text=coord_refusal(
                None, missing, [f for f in CURRENT_PASS_FIELDS if f != missing]))
        line = record_pass({"pass_id": "p-4", "runner_port": 1, "runner_build": "b", "runner_started_at": start,
                            "rows": []}, proxy=shifting)
        if len(writes) != 2 or not line.startswith("ledger UNKNOWN: refused"):
            bad.append(f"record_pass re-sent one level {len(writes) - 1} time(s): {line!r}")
    finally:
        globals()["DROPPABLE_PASS_FIELDS"] = saved_droppable

    door_bad, proxy_ran = door_wording_selftest()
    bad += door_bad

    # The device JWT: an expired source is skipped, never sent.
    home = tempfile.mkdtemp(prefix="triage-jwt-")
    saved = os.environ.get("COORD_DEVICE_JWT")
    try:
        os.makedirs(os.path.join(home, ".qontinui"))
        with open(os.path.join(home, ".qontinui", "coord-device-jwt"), "w") as f:
            f.write(_fake_jwt(2000) + "\n")
        os.environ["COORD_DEVICE_JWT"] = _fake_jwt(500)
        tok, src = device_jwt(now_s=1000, home=home)
        if tok != _fake_jwt(2000) or not src.endswith("coord-device-jwt"):
            bad.append(f"device_jwt(env expired, file live) chose {src!r}")
        tok, why = device_jwt(now_s=5000, home=home)
        if tok is not None or "expired" not in why:
            bad.append(f"device_jwt(both expired) = {tok!r}, {why!r}")
        if jwt_exp("a.b") is not None or jwt_exp("a.%%%.c") is not None:
            bad.append("jwt_exp read a malformed token")
    finally:
        shutil.rmtree(home, ignore_errors=True)
        if saved is None:
            os.environ.pop("COORD_DEVICE_JWT", None)
        else:
            os.environ["COORD_DEVICE_JWT"] = saved
    door_bad, direct_ran = direct_door_selftest()
    bad += door_bad
    shape_bad, shapes = droppable_refusal_selftest()
    bad += shape_bad
    for b in bad:
        print("FAIL: " + b)
    print(f"ledger selftest: {3 + len(since_cases)} row cases, {len(checks)} build checks, 3 lock cases, {len(writers) + 2} never-raises "
          f"cases, outcome mappings, {len(fallback) + 1} door cases, coord-revive wording pins, 3 device-JWT cases, "
          f"7 /mcp door cases, {proxy_ran} unknown-field refusal case(s) run over coord_call and {direct_ran} "
          f"over direct_call, {shapes} refusal-shape cases, 1 re-send bound case, {len(bad)} failure(s)")
    return 1 if bad else 0


def outcome_selftest():
    """The per-row outcome mappings: the close and nudge helpers' (pinned
    against the message prefixes their act functions return), the limit step's
    (hand_off_limited over stubbed doors) and the name step's. Returns failures."""
    import contextlib
    import inspect
    import io
    bad = []
    close_cases = [(True, "DELETE sent; read back: tab gone", "done"),
                   (False, "DELETE answered 409: b'busy'", "failed"),
                   (False, "DELETE sent; read back: listed=True, claude pids still alive=[1]", "failed"),
                   (False, "DELETE errored (URLError: x); read back: listed=None", "failed"),
                   (False, "re-screen now says BUSY: moving", "skipped"),
                   (False, "terminal no longer listed (already closed?)", "skipped")]
    for ok, msg, want in close_cases:
        if cfs.close_outcome(ok, msg) != want:
            bad.append(f"close_outcome({ok}, {msg[:30]!r}) = {cfs.close_outcome(ok, msg)!r}, want {want!r}")
    nudge_cases = [(True, True, "submitted; read back", "done"),
                   (False, True, "submitted; read back: no /next-move command", "sent_unconfirmed"),
                   (False, False, "submit-prompt answered 500: b'x'", "failed"),
                   (False, False, "re-screen now says HELD: x", "skipped")]
    for ok, sent, msg, want in nudge_cases:
        if nss.nudge_outcome(ok, sent, msg) != want:
            bad.append(f"nudge_outcome({ok}, {sent}, {msg[:30]!r}) = {nss.nudge_outcome(ok, sent, msg)!r}")
    # A refused POST whose body read is cut short (IncompleteRead) is still the runner's refusal: submit()
    # returns it, so name_sessions, the aftercare redirect and the hand-off step finish the pass.
    class _TornBody(urllib.error.HTTPError):
        def read(self, *_a):
            raise http.client.IncompleteRead(b"{")

    def _refused(*_a, **_k):
        raise _TornBody("http://127.0.0.1:9/x", 500, "boom", {}, None)
    saved_urlopen = urllib.request.urlopen
    urllib.request.urlopen = _refused
    try:
        try:
            got = submit("t-torn", "/name")
        except Exception as e:  # noqa: BLE001
            got = (None, f"raised {type(e).__name__}: {e}")
    finally:
        urllib.request.urlopen = saved_urlopen
        SUBMITTED.pop("t-torn", None)
    if got[0] is not False or not got[1].startswith(nss.SUBMIT_REFUSED):
        bad.append(f"submit() with a refused POST whose body read is cut short = {got}")
    # The prefixes the mappings key on are the ones the act functions return.
    close_src, nudge_src = inspect.getsource(cfs.close_one), inspect.getsource(nss.nudge_one)
    for src, needle in ((close_src, 'return False, f"' + cfs.DELETE_SENT + 'answered '),
                        (close_src, 'return True, f"' + cfs.DELETE_SENT + '{sent}; read back'),
                        (close_src, 'return False, f"' + cfs.DELETE_SENT + '{sent}; read back'),
                        (nudge_src, 'return False, False, f"' + nss.SUBMIT_REFUSED)):
        if needle not in src:
            bad.append(f"the act function no longer returns {needle!r}: its outcome mapping would misread it")

    # The limit step: held at the re-screen -> skipped; POST refused -> failed;
    # sent and read back by aftercare -> done; sent with no read-back -> sent_unconfirmed.
    g = globals()
    saved = g["ready_to_type"], g["submit"], g["aftercare"], g["screen_text"]
    try:
        g["screen_text"] = lambda tid, chars=3000: ""
        g["ready_to_type"] = lambda tid, *_a, **_k: (tid != "l-held", "held at re-screen", None)
        g["submit"] = lambda tid, msg: (tid != "l-refused", "submit-prompt answered 500" if tid == "l-refused" else "")

        def after(tids, a, own, outcomes=None, **_k):
            outcomes["l-handed"] = "done"
            return 0
        g["aftercare"] = after
        outcomes = {}
        targets = [{"terminalId": t, "name": t} for t in ("l-held", "l-refused", "l-handed", "l-quiet")]
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            hand_off_limited(targets, argparse.Namespace(idle_min=15, cooldown_hours=None), "", outcomes)
        want = {"l-held": "skipped", "l-refused": "failed", "l-handed": "done", "l-quiet": "sent_unconfirmed"}
        if outcomes != want:
            bad.append(f"hand_off_limited outcomes = {outcomes}, want {want}")
    finally:
        g["ready_to_type"], g["submit"], g["aftercare"], g["screen_text"] = saved

    # The name step: from the titles read back and what submit() recorded.
    rec = PassRecorder()
    rec.named([{"terminalId": t} for t in ("n-named", "n-manual", "n-refused", "n-typed", "n-gone", "n-anon")],
              ["n-named"], {"n-named": "sent", "n-refused": "refused", "n-typed": "sent", "n-gone": "sent",
                            "n-anon": "sent"}, {"n-gone": "failed", "n-anon": "unknown"})
    got = {r["terminal_id"]: r["action_outcome"] for r in rec.events[0][2]}
    want = {"n-named": "done", "n-manual": "skipped", "n-refused": "failed", "n-typed": "sent_unconfirmed",
            "n-gone": "failed", "n-anon": "unknown"}
    if got != want:
        bad.append(f"named() outcomes = {got}, want {want}")
    return bad


# coord's accepted sets (overlord_passes.rs RECORD_FIELDS / ROW_FIELDS), in
# coord's order, for the refusal selftests. OLD_* is a coord predating the two
# droppable fields: the shape a writer newer than its coord meets.
CURRENT_PASS_FIELDS = ["pass_id", "runner_port", "runner_build", "runner_started_at", "scope", "filter", "mode",
                       "skipped_steps", "started_at", "ended_at", "exit_code", "step_counts", "verdict_histogram",
                       "overlord_versions", "rows"]
CURRENT_ROW_FIELDS = ["terminal_id", "observed_at", "claude_session_id", "session_name", "tab", "account",
                      "screen_verdict", "verdict", "reason_codes", "state_since_ms", "progress_since_nudge",
                      "nudge_measured_at", "action", "action_outcome", "detail"]
OLD_PASS_FIELDS = [f for f in CURRENT_PASS_FIELDS if f not in DROPPABLE_PASS_FIELDS]
OLD_ROW_FIELDS = [f for f in CURRENT_ROW_FIELDS if f not in DROPPABLE_ROW_FIELDS]


def coord_refusal(field, unknown, accepted):
    """coord's unknown-field refusal as its MCP tool's error text carries it:
    invalid_body()'s object through serde_json's to_string, keys sorted."""
    expected = ", ".join(f"`{f}`" for f in accepted)
    return json.dumps({"accepted_fields": accepted, "detail": f"unknown field `{unknown}`, expected one of {expected}",
                       "error": REFUSED_BODY, "field": field}, sort_keys=True, separators=(",", ":"))


def _fake_call_shape(tool, args):
    """One log entry: the tool, and which tracked fields the write carried."""
    if tool != WRITE_TOOL:
        return tool
    rows = [r for r in args.get("rows") or [] if isinstance(r, dict)]
    carried = [k for k in ("runner_started_at", "brand_new_field") if k in args]
    carried += [f"rows[].{k}" for k in ("nudge_measured_at",) if any(k in r for r in rows)]
    return " ".join([tool] + carried)


def fake_coord(tool, args, st, via=""):
    """coord's two overlord-pass tools as an MCP `tools/call` result, for the
    selftest doors (the fake coord-revive.sh and the loopback /mcp stub). `st`
    holds what this coord accepts (`pass`, `row`), an optional `refuse` text
    it answers every write with, the row fields it accepts but does not store
    (`lose`), the pass it stored, and the call log. Like coord, it refuses the
    first unknown pass field, then the first unknown field of the first row
    carrying one, before storing anything. `via` prefixes the log entry, so
    one log can tell two doors apart."""
    st["log"].append(via + _fake_call_shape(tool, args))

    def error(text):
        return {"content": [{"type": "text", "text": text}], "isError": True}
    if tool == WRITE_TOOL:
        if st.get("refuse"):
            return error(st["refuse"])
        bad = [k for k in args if k not in st["pass"]]
        if bad:
            return error(coord_refusal(None, bad[0], st["pass"]))
        for i, r in enumerate(args.get("rows") or []):
            bad = [k for k in r if k not in st["row"]]
            if bad:
                return error(coord_refusal(f"rows[{i}]", bad[0], st["row"]))
        st["stored"] = args
        body = {"ok": True, "pass_id": args["pass_id"], "row_count": len(args["rows"]), "replayed": False}
    else:
        s = st.get("stored") or {}
        rows = [{k: None if k in st.get("lose", []) else r.get(k) for k in st["row"]} for r in s.get("rows", [])]
        body = {"ok": True, "pass": dict({k: s.get(k) for k in st["pass"] if k != "rows"},
                                         row_count=len(s.get("rows", [])), rows=rows)}
    return {"content": [{"type": "text", "text": json.dumps(body)}]}


def refusal_scenarios():
    """(name, coord state, pass doc, expected line prefix, substrings the line
    must hold, expected call log, write-refusal returned UNKNOWN) for record_pass
    over a coord that refuses unknown fields. Run through the real coord_call
    (door_wording_selftest) and the real direct_call (direct_door_selftest)."""
    start = "2026-11-14T10:00:00.000Z"
    doc = {"pass_id": "p-r", "runner_port": 9876, "runner_started_at": start,
           "rows": [{"terminal_id": "t-a", "verdict": "STOPPED", "nudge_measured_at": start},
                    {"terminal_id": "t-b", "verdict": "BUSY"}]}
    w, both, ok = WRITE_TOOL, f"{WRITE_TOOL} runner_started_at rows[].nudge_measured_at", "ledger: recorded pass p-r"
    with_new = f"{WRITE_TOOL} runner_started_at brand_new_field rows[].nudge_measured_at"

    def coord(pass_fields, row_fields, **more):
        return dict({"pass": pass_fields, "row": row_fields, "log": []}, **more)
    knows_detail = "unknown field `{0}`, expected one of `{0}`"
    return [
        ("pass-level strip", coord(OLD_PASS_FIELDS, CURRENT_ROW_FIELDS), doc, ok,
         ["(sent without runner_started_at: not in coord's accepted_fields)"],
         [both, f"{w} rows[].nudge_measured_at", READ_TOOL], False),
        ("row-level strip", coord(CURRENT_PASS_FIELDS, OLD_ROW_FIELDS), doc, ok,
         ["(sent without rows[].nudge_measured_at: not in coord's accepted_fields)"],
         [both, f"{w} runner_started_at", READ_TOOL], False),
        ("both levels, two refusals", coord(OLD_PASS_FIELDS, OLD_ROW_FIELDS), doc, ok,
         ["(sent without runner_started_at, rows[].nudge_measured_at: not in coord's accepted_fields)"],
         [both, f"{w} rows[].nudge_measured_at", w, READ_TOOL], False),
        ("an unknown field that is not droppable", coord(CURRENT_PASS_FIELDS, CURRENT_ROW_FIELDS),
         dict(doc, brand_new_field=1), "ledger UNKNOWN: ", [], [with_new], True),
        ("a droppable and a non-droppable unknown field", coord(OLD_PASS_FIELDS, CURRENT_ROW_FIELDS),
         dict(doc, brand_new_field=1), "ledger UNKNOWN: ", [], [with_new], True),
        ("a pass refusal from a coord that knows the fields",
         coord(CURRENT_PASS_FIELDS, CURRENT_ROW_FIELDS, refuse=json.dumps(
             {"accepted_fields": CURRENT_PASS_FIELDS, "detail": knows_detail.format("runner_started_at"),
              "error": REFUSED_BODY, "field": None}, sort_keys=True)),
         doc, "ledger UNKNOWN: ", [], [both], True),
        ("a row refusal from a coord that knows the fields",
         coord(CURRENT_PASS_FIELDS, CURRENT_ROW_FIELDS, refuse=json.dumps(
             {"accepted_fields": CURRENT_ROW_FIELDS, "detail": knows_detail.format("nudge_measured_at"),
              "error": REFUSED_BODY, "field": "rows[0]"}, sort_keys=True)),
         doc, "ledger UNKNOWN: ", [], [both], True),
        # The read-back is against the stripped document, so a field that WAS
        # sent is still observed: here coord accepts each row's measured prompt
        # but stores none of it.
        ("stripped, then a sent field not stored",
         coord(OLD_PASS_FIELDS, CURRENT_ROW_FIELDS, lose=["nudge_measured_at"]), doc,
         "ledger UNKNOWN: pass p-r was written, but its read-back holds no matching nudge_measured_at",
         ["(sent without runner_started_at: not in coord's accepted_fields)"],
         [both, f"{w} rows[].nudge_measured_at", READ_TOOL], False),
    ]


def check_refusal_scenario(name, line, log, want_prefix, want_in, want_log, refused, door):
    """The failure lines for one refusal scenario's result."""
    bad = []
    if not line.startswith(want_prefix) or any(s not in line for s in want_in):
        bad.append(f"record_pass over {door}, {name}: {line!r}")
    if refused and door == "coord_call" and "(not re-sent: the door may have carried it)" not in line:
        bad.append(f"record_pass over {door}, {name}: a refusal not re-sent does not say so: {line!r}")
    if log != want_log:
        bad.append(f"record_pass over {door}, {name}: calls {log}, want {want_log}")
    return bad


def droppable_refusal_selftest():
    """droppable_refusal() on shapes no consistent coord sends, which must all
    read as not droppable. Returns (failures, cases run). The pass carries two
    rows, so a row index the regex must refuse is still inside the row bound."""
    doc = {"pass_id": "p", "runner_started_at": "x",
           "rows": [{"terminal_id": "t", "nudge_measured_at": "x"}, {"terminal_id": "u"}]}

    def err(text):
        return nss.SignalUnknown("m", tool_text=text)

    def body(**over):
        return json.dumps(dict({"error": REFUSED_BODY, "field": None, "accepted_fields": OLD_PASS_FIELDS,
                                "detail": "unknown field `runner_started_at`"}, **over), sort_keys=True)
    bad = []
    if droppable_refusal(err(body()), doc) != ("pass", ["runner_started_at"]):
        bad.append(f"droppable_refusal(pass-level) = {droppable_refusal(err(body()), doc)}")
    if droppable_refusal(err(body(field="rows[1]", accepted_fields=OLD_ROW_FIELDS)), doc) != \
            ("rows", ["nudge_measured_at"]):
        bad.append("droppable_refusal(rows[1] of two rows) is not the row level")
    shapes = (("no tool text", nss.SignalUnknown("m")), ("not JSON", err("unknown field `runner_started_at`")),
              ("a list", err("[]")), ("another error", err(body(error="invalid_shape"))),
              ("no field key", err(json.dumps({"error": REFUSED_BODY, "accepted_fields": OLD_PASS_FIELDS}))),
              ("accepted_fields not a list", err(body(accepted_fields="pass_id"))),
              ("accepted_fields not strings", err(body(accepted_fields=[1]))),
              ("field rows[0] with trailing text", err(body(field="rows[0].x", accepted_fields=OLD_ROW_FIELDS))),
              ("field rows[0] with a newline", err(body(field="rows[0]\n", accepted_fields=OLD_ROW_FIELDS))),
              ("field rows[00]", err(body(field="rows[00]", accepted_fields=OLD_ROW_FIELDS))),
              ("field rows[01]", err(body(field="rows[01]", accepted_fields=OLD_ROW_FIELDS))),
              ("field past the rows sent", err(body(field="rows[2]", accepted_fields=OLD_ROW_FIELDS))),
              ("field not a string", err(body(field=0))))
    for label, e in shapes:
        if droppable_refusal(e, doc) is not None:
            bad.append(f"droppable_refusal({label}) = {droppable_refusal(e, doc)}, want None")
    return bad, len(shapes) + 2


def coord_revive_source():
    """coord-revive.sh beside this script (the repository's or the provisioned
    skills tree's), or None."""
    for rel in ((os.pardir, os.pardir, "coord-revive"), (os.pardir, ".claude", "skills", "coord-revive")):
        c = os.path.normpath(os.path.join(_here, *rel, "coord-revive.sh"))
        if os.path.isfile(c):
            return c
    return None


def door_wording_selftest():
    """Pin the not-carried verdicts to coord-revive.sh's own text, check that
    nss.coord_call hands the door's whole verdict line up uncut, pin the door's
    tool-error contract, and run the unknown-field refusal scenarios through
    the real coord_call. Returns (failures, refusal scenarios run)."""
    bad = []
    src_path = coord_revive_source()
    if src_path is None:
        return ["coord-revive.sh not found beside this script: the fallback's verdict words cannot be pinned"], 0
    with open(src_path, encoding="utf-8", errors="replace") as f:
        src = f.read()
    for token, printed in list(NOT_CARRIED_VERDICTS.items()) + [("verdict line", DOOR_VERDICT_LINE)]:
        if printed not in src:
            bad.append(f"coord-revive.sh no longer prints {printed!r} ({token}): the /mcp fallback would never fire")
    envelope_sh = door_envelope_sh(src_path)
    door_pieces, contract_bad = door_result_contract(src, envelope_sh, run=os.name != "nt")
    bad += contract_bad
    # No door at all: coord_call's own message.
    saved_door = nss.coord_door
    try:
        nss.coord_door = lambda: None
        try:
            nss.coord_call(WRITE_TOOL, {})
            bad.append("coord_call with no door did not raise")
        except nss.SignalUnknown as e:
            if not door_never_carried(e):
                bad.append(f"coord_call's no-door message is not read as not carried: {e}")
    finally:
        nss.coord_door = saved_door
    if os.name == "nt":
        return bad, 0  # the fake door below is a POSIX script
    if door_pieces is None:
        return bad + ["the fake door cannot answer through coord-revive.sh's own call arm (see above)"], 0
    tmp = tempfile.mkdtemp(prefix="triage-door-")
    saved = os.environ.get("NSS_COORD_DOOR")
    ran = 0
    try:
        fake = os.path.join(tmp, "door")
        line = ("coord-revive: call -> COORD_MCP_PROXY_UNAUTHORIZED (the forwarder at http://127.0.0.1:9876/coord-mcp "
                "rejected the nonce in /w/.mcp.json; HTTP 401). The BINDING was superseded or never registered")
        with open(fake, "w") as f:
            f.write(f"#!/bin/sh\necho '{line}' >&2\necho '  Recovery for THIS caller: start a new session' >&2\nexit 1\n")
        os.chmod(fake, 0o755)
        os.environ["NSS_COORD_DOOR"] = fake
        try:
            nss.coord_call(WRITE_TOOL, {})
            bad.append("the fake door's exit 1 did not raise")
        except nss.SignalUnknown as e:
            if e.door_verdict != line or not door_never_carried(e) or "Recovery" not in str(e):
                bad.append(f"coord_call's door_verdict = {e.door_verdict!r} (message {e})")
        # The real rpc_print_result, alone: a coord isError result is printed on
        # stdout with status 0, which is what lets coord_call read the refusal.
        result = {"content": [{"type": "text", "text": coord_refusal(None, "runner_started_at", OLD_PASS_FIELDS)}],
                  "isError": True}
        p, why = run_bash(["bash", "-c", 'set -u; . "$1"; eval "$2"; printf %s "$3" | rpc_print_result', "rpc",
                           envelope_sh, shell_function(src, "rpc_print_result"),
                           json.dumps({"jsonrpc": "2.0", "id": 1, "result": result})])
        try:
            printed = json.loads(p.stdout) if p is not None else None
        except ValueError:
            printed = None
        if p is None:
            bad.append(f"coord-revive.sh's rpc_print_result could not be run: {why}")
        elif p.returncode != 0 or printed != result:
            bad.append(f"coord-revive.sh's rpc_print_result on an isError result exited {p.returncode} and printed "
                       f"{p.stdout[:120]!r} on stdout (stderr {p.stderr[:120]!r}); coord_call reads neither")
        # coord's sorted-key unknown-field refusal through the real coord_call,
        # over a door that runs coord-revive.sh's extracted call arm (door_shell)
        # for the config kind it is written for.
        coord_py = os.path.join(tmp, "fake_coord.py")
        with open(coord_py, "w") as f:
            f.write(FAKE_COORD_DOOR)

        def write_door(kind):
            with open(fake, "w") as f:
                f.write(f'#!/usr/bin/env bash\nVBODY=$("{sys.executable}" -B "{coord_py}" "{os.path.abspath(__file__)}"'
                        f' "$@") || exit $?\n' + door_shell(door_pieces, envelope_sh, kind))
        state = os.path.join(tmp, "coord-state.json")
        os.environ["TS_FAKE_COORD_STATE"] = state

        def not_direct(tool, _args):
            calls.append("DIRECT " + tool)
            raise nss.SignalUnknown("the selftest's /mcp door must not be reached")
        # Every scenario over the proxy-kind door, and the pass-level strip
        # again over the stdio-kind one, whose `0)` branch exits on its own line.
        runs = [("proxy", sc) for sc in refusal_scenarios()]
        runs += [("stdio", sc) for sc in refusal_scenarios() if sc[0] == "pass-level strip"]
        for kind, (name, st, doc, want_prefix, want_in, want_log, refused) in runs:
            write_door(kind)
            with open(state, "w") as f:
                json.dump(st, f)
            calls = []
            line = record_pass(doc, direct=not_direct)
            with open(state) as f:
                log = json.load(f)["log"] + calls
            bad += check_refusal_scenario(f"{name} ({kind} door)", line, log, want_prefix, want_in, want_log,
                                          refused, "coord_call")
            ran += 1
        write_door("proxy")

        # The session door refuses a droppable field, then does not carry the
        # re-send: the /mcp fallback must send the STRIPPED pass, and its
        # read-back runs against that.
        def over_mcp(tool, args):
            with open(state) as f:
                st = json.load(f)
            out = fake_coord(tool, args, st, via="mcp ")
            with open(state, "w") as f:
                json.dump(st, f)
            return mcp_door_body(tool, {"jsonrpc": "2.0", "id": 1, "result": out})
        name = "proxy strip, re-send not carried, /mcp fallback"
        st, doc = next((sc[1], sc[2]) for sc in refusal_scenarios() if sc[0] == "pass-level strip")
        with open(state, "w") as f:
            json.dump(dict(st, dead_after=1), f)
        line = record_pass(doc, direct=over_mcp)
        with open(state) as f:
            log = json.load(f)["log"]
        bad += check_refusal_scenario(
            name, line, log, "ledger: recorded pass p-r",
            ["over coord's /mcp door (the session door did not carry it: coord-revive: call -> CONNECT_REFUSED",
             "(sent without runner_started_at: not in coord's accepted_fields)"],
            [f"{WRITE_TOOL} runner_started_at rows[].nudge_measured_at",
             f"mcp {WRITE_TOOL} rows[].nudge_measured_at", f"mcp {READ_TOOL}"], False, "coord_call")
        ran += 1
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
        os.environ.pop("TS_FAKE_COORD_STATE", None)
        if saved is None:
            os.environ.pop("NSS_COORD_DOOR", None)
        else:
            os.environ["NSS_COORD_DOOR"] = saved
    return bad, ran


# coord-revive.sh's `call` verb hands a tool's own error to coord_call through
# its HTTP-200 arm: the body is piped through rpc_print_result, `VRC=$?`, and a
# `case "$VRC" in` block maps that status to the script's exit. coord_call
# reads exit 0 with the `.result` on stdout as the tool's answer. An isError
# result is such a `.result`; were it routed to stderr, or to a non-zero exit,
# coord_call would never see coord's refusal and record_pass could not re-send
# without the field it names. The selftest extracts DOOR_FUNCTIONS and that
# block from the script's text and runs them under `set -u`, as the script
# itself runs, with DOOR_ARM_VARS set to placeholders: the block alone for
# each status and each config kind the script assigns to OWN_CFG_KIND, and
# pipe plus block as the fake door that coord_call is run over.
RPC_RESULT_PIPE = """printf '%s' "$VBODY" | rpc_print_result\n"""
VRC_CASE_OPEN = 'case "$VRC" in'
CASE_LABEL_RE = re.compile(r"\(?\s*([^()]*?)\s*\)(.*)$")
CASE_TERMINATORS = (";;&", ";;", ";&")
EXIT_RE = re.compile(r"\bexit\s+([0-9]+)\b")
# The functions the call arm runs, extracted from coord-revive.sh with it.
DOOR_FUNCTIONS = ("rpc_print_result", "rpc_result_rows", "one_line")
# Every variable the HTTP-200 arm and DOOR_FUNCTIONS read, beside VBODY and
# OWN_CFG_KIND, which each run sets, and JSON_READER, which is envelope.sh's
# reader. A variable the arm starts to read that is missing here is unbound
# under `set -u` and fails the selftest: add it here with a placeholder.
DOOR_ARM_VARS = {
    "VERB": "call",
    "CFG_URL": "http://127.0.0.1:9/coord-mcp",
    "OWN_CFG_PATH": "/selftest/.mcp.json",
    "CFG_KEY_HEADER": "X-Selftest-Key",
    "CFG_CRED_PATH": "/selftest/coord-credential",
    "CFG_DOOR_SHIM": "/selftest/coord-mcp-shim.py",
    # The call-tenant module's scratch dir: call_tenant_after reads the body
    # the arm stored there (plan 2026-11-23-coord-revive-call-acts-in-an-
    # unchecked-tenant).
    "TMPD": "/selftest/tmp",
}
# Functions the HTTP-200 arm calls that coord-revive.sh SOURCES from
# lib/coord-revive-call-tenant.sh rather than defines, so shell_function cannot
# extract them. They print only `coord-revive: TENANT...` lines (stderr) and the
# OK line's `source=` label, never the result or the exit, so a stub that keeps
# their output shape is enough for the exit contract this selftest pins.
DOOR_MODULE_STUBS = (
    "call_tenant_after() { :; }\n"
    "cfg_ownership_label() { printf 'source=selftest'; }\n"
)
OWN_CFG_KIND_RE = re.compile(r"\bOWN_CFG_KIND=([A-Za-z_]+)")
# The config kinds coord-revive.sh assigns today; the selftest fails when the
# script stops assigning one, rather than silently running fewer.
DOOR_CFG_KINDS = ("proxy", "stdio")
VRC_STATUSES = (0, 1, 2, 3, 5)
# The bodies status 0 is run with: one with no list key, and one with zero rows
# under a known list key, which takes the arm's advisory branch.
VRC_ZERO_BODIES = ("{}", '{"jsonrpc":"2.0","id":1,"result":{"hits":[]}}')
SHELL_FAULTS = ("unbound variable", "command not found")


def shell_function(src, name):
    """The source of shell function `name` in `src` (`name() {` to the first
    `}` in column 0), or None."""
    m = re.search(rf"^{re.escape(name)}\(\) \{{\n.*?^\}}\n", src, re.MULTILINE | re.DOTALL)
    return m.group(0) if m else None


def vrc_case_block(src):
    """The `case "$VRC" in ... esac` block that directly follows the
    rpc_print_result pipe and `VRC=$?` in coord-revive.sh's text `src`, ending
    at its own `esac`; or None."""
    at = src.find(RPC_RESULT_PIPE)
    if at < 0:
        return None
    lines = src[at + len(RPC_RESULT_PIPE):].split("\n")
    if len(lines) < 2 or lines[0].strip() != "VRC=$?" or lines[1].strip() != VRC_CASE_OPEN:
        return None
    depth, out = 0, []
    for ln in lines[1:]:
        s = strip_comment(ln).strip()
        if s.startswith("case ") and s.endswith(" in"):
            depth += 1
        if s == "esac" or s.startswith(("esac ", "esac;")):
            depth -= 1
            if depth == 0:
                return "\n".join(out + [ln[:ln.index("esac") + 4]]) + "\n"
        out.append(ln)
    return None


def strip_comment(line):
    """`line` without its trailing shell comment (a `#` outside quotes, at the
    start of the line or after whitespace), right-stripped."""
    quote, i = None, 0
    while i < len(line):
        ch = line[i]
        if ch == "\\" and quote != "'":
            i += 2
            continue
        if quote:
            if ch == quote:
                quote = None
        elif ch in "'\"":
            quote = ch
        elif ch == "#" and (i == 0 or line[i - 1].isspace()):
            return line[:i].rstrip()
        i += 1
    return line.rstrip()


def case_arms(block):
    """[(patterns, code lines)] for each arm of the case block `block` (its
    `case ... in` line first, its `esac` last), in order, or None when the text
    does not parse as arms. Patterns are the label split on `|`, quotes
    removed; code lines are the arm's text from after the label to the `;;`
    (or `;&`, `;;&`) that ends it outside any nested case, comments stripped."""
    arms, cur, depth = [], None, 0
    for ln in block.split("\n")[1:]:
        code = strip_comment(ln).strip()
        if cur is None:
            if not code:
                continue
            if code == "esac":
                return arms
            m = CASE_LABEL_RE.match(code)
            if m is None or not m.group(1):
                return None
            pats = [p.strip() for p in m.group(1).split("|")]
            cur = ([p[1:-1] if len(p) >= 2 and p[0] == p[-1] and p[0] in "'\"" else p for p in pats], [])
            arms.append(cur)
            code = m.group(2).strip()
        if code.startswith("case ") and code.endswith(" in"):
            depth += 1
        elif depth and (code == "esac" or code.startswith(("esac ", "esac;"))):
            depth -= 1
        cur[1].append(code)
        if depth == 0 and code.endswith(CASE_TERMINATORS):
            cur = None
    return None


def first_arm(arms, status):
    """The index of the arm `case` runs for `status`, or None."""
    return next((i for i, (pats, _) in enumerate(arms) if any(fnmatch.fnmatchcase(str(status), p) for p in pats)),
                None)


def run_bash(argv, timeout=60):
    """subprocess.run for the door-contract selftests: (completed, None), or
    (None, why) when bash could not be run or did not finish."""
    try:
        return subprocess.run(argv, capture_output=True, text=True, encoding="utf-8", errors="replace",
                              timeout=timeout, check=False), None
    except (subprocess.TimeoutExpired, OSError) as e:
        return None, f"{type(e).__name__}: {e}"


def door_head(envelope_sh, kind):
    """The bash text every door-contract run starts with: `set -u` (as
    coord-revive.sh runs), envelope.sh, its reader as JSON_READER, the
    DOOR_ARM_VARS placeholders and OWN_CFG_KIND=`kind`."""
    return ("set -u\n" + f". {shlex.quote(envelope_sh)}\n" + 'JSON_READER="$ENVELOPE_READER"\n'
            + "".join(f"{k}={shlex.quote(v)}\n" for k, v in DOOR_ARM_VARS.items())
            + f"OWN_CFG_KIND={shlex.quote(kind)}\n" + DOOR_MODULE_STUBS)


def door_shell(pieces, envelope_sh, kind):
    """The bash text that answers like coord-revive.sh's HTTP-200 call arm for
    config kind `kind`, reading the JSON-RPC body from $VBODY (set before it):
    door_head, then DOOR_FUNCTIONS, the pipe, `VRC=$?` and the VRC block as
    extracted, then `exit 97`, which only a block that falls through reaches."""
    fns, block = pieces
    return door_head(envelope_sh, kind) + fns + RPC_RESULT_PIPE + "VRC=$?\n" + block + "exit 97\n"


def door_result_contract(src, envelope_sh, run=True):
    """(pieces, failures) from coord-revive.sh's text `src`, where pieces is
    (DOOR_FUNCTIONS' source, the VRC case block) for door_shell, or None when
    one is gone. Checked from the text: the block parses as case arms; the arm
    `case` takes for status 0 ends in `exit 0 ;;` (comments ignored); no arm
    `case` takes for a status in 1..255 names `exit 0`; the script still
    assigns every DOOR_CFG_KINDS kind. Checked by running (only when `run`),
    each run being door_head plus DOOR_FUNCTIONS plus `VBODY`, `VRC=<status>`
    and the block: status 0 once per kind the script assigns and per
    VRC_ZERO_BODIES body exits 0; each status in VRC_STATUSES, and the lowest
    status each other arm takes, exits non-zero and as that arm's own last
    `exit N` names; no run prints a SHELL_FAULTS error."""
    bad = []
    fns = {name: shell_function(src, name) for name in DOOR_FUNCTIONS}
    for name, fn in fns.items():
        if fn is None:
            bad.append(f"coord-revive.sh no longer defines {name}(): the door's tool-error contract is unpinned")
    block = vrc_case_block(src)
    if block is None:
        gone = ("coord-revive.sh's call arm no longer pipes the body through rpc_print_result into "
                "`VRC=$?` and a `case \"$VRC\" in` block: the door's tool-error contract is unpinned")
        return None, bad + [gone]
    arms = case_arms(block)
    if arms is None:
        return None, bad + ["coord-revive.sh's VRC case block does not parse as case arms: its contract is unpinned"]
    zero = first_arm(arms, 0)
    zero_code = [c for c in arms[zero][1] if c] if zero is not None else []
    if not zero_code or not zero_code[-1].endswith("exit 0 ;;"):
        bad.append("coord-revive.sh's VRC case does not take status 0 into an arm ending in `exit 0 ;;`: a coord "
                   "isError refusal printed by rpc_print_result would not exit 0")
    taken = {}
    for status in range(1, 256):
        taken.setdefault(first_arm(arms, status), status)
    for i, status in taken.items():
        if i is not None and any(m.group(1) == "0" for c in arms[i][1] for m in EXIT_RE.finditer(c)):
            bad.append(f"coord-revive.sh's VRC arm `{'|'.join(arms[i][0])})` takes status {status} and exits 0: "
                       "a status other than 0 reads as a result")
    kinds = sorted(set(OWN_CFG_KIND_RE.findall(src)))
    for kind in DOOR_CFG_KINDS:
        if kind not in kinds:
            bad.append(f"coord-revive.sh no longer assigns OWN_CFG_KIND={kind}: DOOR_CFG_KINDS is out of date")
    if None in fns.values():
        return None, bad
    pieces = ("".join(fns[name] for name in DOOR_FUNCTIONS), block)
    if not run:
        return pieces, bad
    if envelope_sh is None:
        return None, bad + ["no envelope.sh beside coord-revive.sh to run its call arm with"]
    runs = [(0, kind, body) for kind in kinds for body in VRC_ZERO_BODIES]
    runs += [(s, DOOR_CFG_KINDS[0], "{}") for s in sorted(set(VRC_STATUSES[1:]) | {s for i, s in taken.items()
                                                                                 if i is not None})]
    for status, kind, body in runs:
        arm = first_arm(arms, status)
        named = [m.group(1) for c in (arms[arm][1] if arm is not None else []) for m in EXIT_RE.finditer(c)]
        script = door_head(envelope_sh, kind) + pieces[0] + f"VBODY={shlex.quote(body)}\nVRC={status}\n" + block
        p, why = run_bash(["bash", "-c", script + "exit 97\n"])
        at = f"status {status}, OWN_CFG_KIND={kind}, body {body}"
        if p is None:
            bad.append(f"coord-revive.sh's VRC case could not be run ({at}): {why}")
            continue
        fault = next((ln for ln in p.stderr.splitlines() if any(s in ln for s in SHELL_FAULTS)), None)
        if fault is not None:
            bad.append(f"coord-revive.sh's VRC case fails under set -u ({at}): {fault[:160]}")
        if p.returncode == 97:
            bad.append(f"coord-revive.sh's VRC case falls through its own arm ({at}): the real script would run on "
                       "past the call verb instead of exiting")
        elif (p.returncode == 0) != (status == 0):
            bad.append(f"coord-revive.sh's VRC case exits {p.returncode} ({at}): "
                       + ("a printed result does not exit 0" if status == 0 else "a non-result exits 0"))
        elif status and named and p.returncode != int(named[-1]):
            bad.append(f"coord-revive.sh's VRC case exits {p.returncode} ({at}), not the exit {named[-1]} its arm "
                       "names: coord_call would read the wrong verdict")
    return pieces, bad


def door_envelope_sh(src_path):
    """The envelope.sh coord-revive.sh sources (the repository's, or its
    bundled render), or None."""
    here = os.path.dirname(src_path)
    for rel in ((os.pardir, os.pardir, os.pardir, "scripts", "lib"), ("_scripts", "lib")):
        c = os.path.normpath(os.path.join(here, *rel, "envelope.sh"))
        if os.path.isfile(c):
            return c
    return None


# The fake coord-revive.sh `call` verb door_wording_selftest runs: fake_coord()
# from this file, over the state file $TS_FAKE_COORD_STATE names, printed as the
# JSON-RPC body the door's rpc_print_result reads. After `dead_after` calls it
# carries nothing and prints a not-carried verdict, as a dead port does.
FAKE_COORD_DOOR = (
    "import importlib.util, json, os, sys\n"
    "spec = importlib.util.spec_from_file_location('ts', sys.argv[1])\n"
    "m = importlib.util.module_from_spec(spec)\n"
    "spec.loader.exec_module(m)\n"
    "path = os.environ['TS_FAKE_COORD_STATE']\n"
    "with open(path) as f:\n"
    "    st = json.load(f)\n"
    "st['calls'] = st.get('calls', 0) + 1\n"
    "dead = st.get('dead_after') is not None and st['calls'] > st['dead_after']\n"
    "out = None if dead else m.fake_coord(sys.argv[3], json.loads(sys.argv[4]), st)\n"
    "with open(path, 'w') as f:\n"
    "    json.dump(st, f)\n"
    "if dead:\n"
    "    sys.stderr.write('coord-revive: call -> CONNECT_REFUSED (dead port - no listener) '\n"
    "                     '(door http://127.0.0.1:9876/coord-mcp)\\n')\n"
    "    sys.exit(1)\n"
    "print(json.dumps({'jsonrpc': '2.0', 'id': 1, 'result': out}))\n")


def direct_door_selftest():
    """direct_call() against loopback stubs of coord's /mcp door: the body, the
    bearer it sends, the tool's own error text, an HTTP refusal, a redirect it
    must not follow (the second stub must never see the bearer), and the
    refusal to send a token over plain http to a remote host. The stubs are
    reached with no proxy, so an http_proxy in the environment cannot divert
    them. Returns (failure lines, unknown-field refusal scenarios run)."""
    import http.server
    import threading
    bad, seen, elsewhere, coord_state, ran = [], [], [], {}, 0
    token = _fake_jwt(time.time() + 3600)
    no_proxy = door_opener({})

    class Elsewhere(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            elsewhere.append(self.headers.get("Authorization"))
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b"{}")
        do_GET = do_POST  # urllib's default redirect re-issues a POST as a GET

        def log_message(self, *_a):
            pass
    other = http.server.HTTPServer(("127.0.0.1", 0), Elsewhere)
    threading.Thread(target=other.serve_forever, daemon=True).start()

    class Stub(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            frame = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            seen.append((self.path, self.headers.get("Authorization"), frame["params"]["name"]))
            if "case" not in frame["params"]["arguments"]:  # a pass: the refusal scenarios' coord answers it
                result = fake_coord(frame["params"]["name"], frame["params"]["arguments"], coord_state)
                self.send_response(200)
                self.end_headers()
                self.wfile.write(json.dumps({"jsonrpc": "2.0", "id": 1, "result": result}).encode())
                return
            if frame["params"]["arguments"]["case"] == "redirect":
                self.send_response(302)
                self.send_header("Location", f"http://127.0.0.1:{other.server_port}/mcp")
                self.end_headers()
                return
            reply = {"body": {"ok": True, "pass_id": "p"}, "error": None}.get(frame["params"]["arguments"]["case"])
            if frame["params"]["arguments"]["case"] == "http":
                self.send_response(401)
                self.end_headers()
                self.wfile.write(b'{"error":"unauthorized"}')
                return
            text = json.dumps(reply) if reply is not None else "unknown tool: x"
            result = {"content": [{"type": "text", "text": text}]}
            if reply is None:
                result["isError"] = True
            self.send_response(200)
            self.end_headers()
            self.wfile.write(json.dumps({"jsonrpc": "2.0", "id": 1, "result": result}).encode())

        def log_message(self, *_a):
            pass
    server = http.server.HTTPServer(("127.0.0.1", 0), Stub)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    saved = {k: os.environ.get(k) for k in ("COORD_HTTP_URL", "COORD_DEVICE_JWT")}
    try:
        os.environ["COORD_HTTP_URL"] = f"http://127.0.0.1:{server.server_port}/"
        os.environ["COORD_DEVICE_JWT"] = token
        cases = (("body", None), ("error", "the tool answered an error, not a body: 'unknown tool: x'"),
                 ("http", "answered HTTP 401"))
        cases += (("redirect", "answered a redirect (HTTP 302"),)
        for case, want_err in cases:
            try:
                got, err = direct_call(WRITE_TOOL, {"case": case}, opener=no_proxy), ""
            except nss.SignalUnknown as e:
                got, err = None, str(e)
            if (want_err is None and got != {"ok": True, "pass_id": "p"}) or (want_err and want_err not in err):
                bad.append(f"direct_call({case}) = {got!r}, {err!r}")
        if seen and seen[0] != ("/mcp", "Bearer " + token, WRITE_TOOL):
            bad.append(f"direct_call sent {seen[0][0]!r} for {seen[0][2]!r}, or not the device JWT as the bearer")
        if elsewhere:
            bad.append(f"direct_call followed a redirect and sent {len(elsewhere)} request(s) to its Location")
        if not any(isinstance(h, _NoRedirect) for h in door_opener().handlers):
            bad.append("the production opener follows redirects")
        # coord's sorted-key unknown-field refusal through the real direct_call,
        # reached after the session door proved it never carried the pass.
        def no_door(_tool, _args):
            raise nss.SignalUnknown(NO_DOOR + ", or no Git Bash to run it")

        def over_mcp(tool, args):
            return direct_call(tool, args, opener=no_proxy)
        for name, st, doc, want_prefix, want_in, want_log, refused in refusal_scenarios():
            coord_state.clear()
            coord_state.update(st)
            line = record_pass(doc, proxy=no_door, direct=over_mcp)
            want_in = want_in + (["over coord's /mcp door"] if not refused else [])
            bad += check_refusal_scenario(name, line, coord_state["log"], want_prefix, want_in, want_log, refused,
                                          "direct_call")
            ran += 1
        sent = len(seen)
        os.environ["COORD_HTTP_URL"] = "http://coord.example.invalid"
        try:
            direct_call(WRITE_TOOL, {"case": "body"}, opener=no_proxy)
            bad.append("direct_call sent a device JWT over plain http to a remote host")
        except nss.SignalUnknown as e:
            if "refusing" not in str(e) or len(seen) != sent:
                bad.append(f"direct_call over remote http: {e}")
    finally:
        for srv in (server, other):
            srv.shutdown()
            srv.server_close()
        for k, v in saved.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v
    return bad, ran


if __name__ == "__main__":
    sys.exit(run())
