#!/usr/bin/env python3
"""The manual-test co-pilot duty: the typed tab census, the preference flip, the
new-tab pick with its confirm window, and the state-neutral restore.

Usage (every subcommand prints ONE typed verdict line on stdout):

  copilot-tab-duty.py tabs --health-url U --auth-header-file F [--door NAME]
      ids comma-joined (an empty line for none), or UNKNOWN.
  copilot-tab-duty.py gate-probe --health-url U
      GATED (a 401 without a bearer), or UNGATED:<code> (000 = no answer).
  copilot-tab-duty.py reset --state S
      RESET, or RESET_FAILED:<why>. A NEW run calls it first; a relaunch never does.
  copilot-tab-duty.py arm --state S --duty D --account-sha H --health-url U
                          --relay-auth-header-file F --pref-url P --pref-auth-header-file G [--door NAME]
      ARMED wrote=<0|1> before=<ids> | ALREADY_ON before=<ids> |
      NOTHING_WRITTEN:<reason> | ARM_FAILED:<reason>[ wrote_earlier=1]
  copilot-tab-duty.py capture --state S --health-url U --auth-header-file F [--door NAME]
                              [--poll 60 --confirm-from 30 --confirm-end 90]
      TAB <id> | AMBIGUOUS:<ids> | UNKNOWN[ seen=<id>] | NOT_SEEN_AGAIN <id> | NONE
  copilot-tab-duty.py restore --state S --duty D --pref-url P --pref-auth-header-file G
                              --health-url U --relay-auth-header-file F [--door NAME]
      RESTORED | DUTY_MET | NO_DUTY | DEFERRED:<reason> duty kept at <D> |
      NOT_ATTEMPTED:<reason> duty kept at <D> | NOT_CONFIRMED write=<x> readback=<y> duty kept at <D>
  copilot-tab-duty.py --selftest

Exit codes: 0 the verdict is the good one (ids read, ARMED/ALREADY_ON, TAB,
RESTORED/DUTY_MET/NO_DUTY, RESET); 1 a definite stop or residue; 3 UNKNOWN (an
unreadable tab list or state file).

Callers: /manual-test (step 3-6 fence) and /manual-test-coord (Step 0.6 and
Step 8.4). Plan 2026-11-29-manual-test-copilot-duty-one-helper-and-password-off-env,
Phase 2; the invariants are the Coord-Handoff lines of PR #3109 in the repository
that publishes these skills.

THE INVARIANTS, each pinned by a selftest mutant that must turn the run red:
  1. A relay read is UNKNOWN for anything but three lists of string ids
     (`data.connectedTabs`, `data.parkedTabs`, `data.wsClientIds`, through the
     typed envelope reader), and every consumer stops or defers on UNKNOWN.
  2. `arm` reads the tab list BEFORE it writes the preference, so an unreadable
     relay stops the run with nothing changed.
  3. `copilot_skip` (the pre-launch list at write time, never re-read by a
     relaunch) and `our_tabs` (every tab this run took) survive a relaunch:
     they live in the per-account state file, not in shell variables.
  4. Every exit after the preference write runs the restore. The helper's part:
     a relaunch whose state says this run already wrote prints
     `ARM_FAILED:<r> wrote_earlier=1`, never NOTHING_WRITTEN, so the command's
     `case` restores; and `restore` is idempotent (NO_DUTY when nothing is owed).
  The confirm window is a WINDOW (reads every 5 s to the 30 s mark, then every
  2 s to 90 s), never one read: one /health answer is one relay instance's sample.

FILES. Both live at deterministic per-account paths the command builds from the
account sha alone, so a fresh shell finds them with no exported variable:
  duty   $HOME/.qontinui/manual-test/copilot-restore-<sha>.json
         {"account_sha","restore_to":false,"written_at"}, written BEFORE the
         preference write.
  state  $HOME/.qontinui/manual-test/copilot-state-<sha>.json
         {"copilot_wrote","copilot_skip","before_tabs","our_tabs"}, 0600, owned
         by this helper. A NEW run clears it with `reset`; with no live duty
         file, `arm` treats its write record as stale.
`restore` deletes the duty only on RESTORED or DUTY_MET, and the state file with
it on RESTORED, DUTY_MET or NO_DUTY.

THE CREDENTIAL. Every call that needs a bearer reads it from a header FILE the
command staged (`Name: value` lines, the `curl -H @file` format). Never argv,
never the environment. This helper mints nothing: the command's own
`refresh_idt` re-mints before calling it.

Stdlib only, plus lib/envelope.py beside it.
"""
import argparse
import contextlib
import datetime as dt
import http.client
import http.server
import io
import json
import os
import shutil
import socket
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request

# The helper runs from a provisioned skill directory, which must not collect a __pycache__.
sys.dont_write_bytecode = True
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "lib"))
from envelope import EnvelopeUnknown, load  # noqa: E402

UNKNOWN = "UNKNOWN"
PREF_KEY = "ui_bridge_co_pilot_enabled"
TAB_KEYS = ("data.connectedTabs", "data.parkedTabs", "data.wsClientIds")
DUTY_MAX_AGE_S = 86400
STAMP = "%Y-%m-%dT%H:%M:%SZ"

#: Set only by --selftest's mutation control. Each value names one invariant
#: broken on purpose; the selftest must go red under every one of them.
_MUTANT = None


class Clock:
    """Real time. The selftest swaps in a fake so the 90 s window runs instantly."""

    def now(self):
        return time.monotonic()

    def sleep(self, seconds):
        time.sleep(seconds)

    def utcnow(self):
        return dt.datetime.now(dt.timezone.utc)


CLOCK = Clock()


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    """Answer a 3xx as itself, as `curl -s` without -L does: never carry the bearer elsewhere."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


_OPENER = urllib.request.build_opener(_NoRedirect)


# ---------------------------------------------------------------- transport
def read_headers(path):
    """The `Name: value` lines of a staged header file, as a dict."""
    headers = {}
    with open(path, encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            name, sep, value = line.partition(":")
            if not sep or not name.strip():
                raise ValueError("a header line in %s is not `Name: value`" % path)
            headers[name.strip()] = value.strip()
    if not headers:
        raise ValueError("the header file %s is empty" % path)
    return headers


def _request(method, url, headers=None, body=None, timeout=20):
    """(status, body bytes); status is None when nothing answered."""
    req = urllib.request.Request(url, data=body, method=method, headers=dict(headers or {}))
    try:
        with _OPENER.open(req, timeout=timeout) as r:
            return r.status, r.read()
    except urllib.error.HTTPError as e:
        try:
            data = e.read()
        except (OSError, http.client.HTTPException):
            # The status line arrived; only the error body is unreadable. Keep the
            # status (gate_probe needs a 401) with an empty body, which every body
            # reader renders UNKNOWN. An exception raised in this block is not
            # caught by the sibling clause below, so it must be caught here.
            data = b""
        return e.code, data
    except (urllib.error.URLError, OSError, ValueError, http.client.HTTPException):
        # HTTPException: IncompleteRead, BadStatusLine, LineTooLong -- a truncated or
        # malformed answer is no answer, so every reader above renders it UNKNOWN.
        return None, b""


def _note(msg):
    print("copilot-tab-duty: " + msg, file=sys.stderr)


# ---------------------------------------------------------------- relay reads
def _id_list(value):
    return isinstance(value, list) and all(isinstance(x, str) for x in value)


def read_tabs(health_url, header_file, door):
    """The account's tab ids (ordered, deduplicated), or None for UNKNOWN.

    UNKNOWN covers everything but three lists of str: no answer, a non-2xx, a
    body that is not JSON, an absent key, `null`, another shape, a list holding
    a non-string. Never read as "no tabs" (invariant 1)."""
    tabs = _read_tabs(health_url, header_file, door)
    if tabs is None and _MUTANT == "unknown_as_empty":
        return []
    return tabs


def _read_tabs(health_url, header_file, door):
    try:
        headers = read_headers(header_file)
    except (OSError, ValueError, UnicodeDecodeError) as exc:
        _note("UNKNOWN: cannot read the relay header file: %s" % exc)
        return None
    status, body = _request("GET", health_url, headers, timeout=10)
    if status is None or not 200 <= status < 300:
        _note("UNKNOWN: %s answered %s" % (door, status if status is not None else "nothing"))
        return None
    try:
        env = load(body, door=door, source=health_url)
        lists = [env.require_key(k)[0] for k in TAB_KEYS]
    except EnvelopeUnknown as exc:
        _note(str(exc))
        return None
    ids = []
    for key, value in zip(TAB_KEYS, lists):
        if not _id_list(value):
            _note("UNKNOWN: %s %s is %s, not a list of ids" % (door, key, type(value).__name__))
            return None
        ids.extend(value)
    return list(dict.fromkeys(t for t in ids if t))


def gate_probe(health_url):
    """GATED only for a 401 to a request with no bearer: only a gated relay filters /health to the account."""
    status, _ = _request("GET", health_url, {}, timeout=10)
    return "GATED" if status == 401 else "UNGATED:%s" % (status if status is not None else "000")


# ---------------------------------------------------------------- preference
def _pref_from(status, body, door, url):
    if status is None or not 200 <= status < 300:
        _note("UNKNOWN: %s answered %s" % (door, status if status is not None else "nothing"))
        return UNKNOWN
    try:
        value, _ = load(body, door=door, source=url).require_key(PREF_KEY)
    except EnvelopeUnknown as exc:
        _note(str(exc))
        return UNKNOWN
    if value is True:
        return "true"
    if value is False:
        return "false"
    _note("UNKNOWN: %s %s is %r, not a boolean" % (door, PREF_KEY, value))
    return UNKNOWN


def read_pref(url, header_file):
    """true | false | UNKNOWN."""
    try:
        headers = read_headers(header_file)
    except (OSError, ValueError, UnicodeDecodeError) as exc:
        _note("UNKNOWN: cannot read the preferences header file: %s" % exc)
        return UNKNOWN
    status, body = _request("GET", url, headers, timeout=20)
    return _pref_from(status, body, "GET /api/v1/users/me/preferences", url)


def write_pref(url, header_file, value):
    """Write the preference; return what the write's own answer says (true | false | UNKNOWN)."""
    try:
        headers = read_headers(header_file)
    except (OSError, ValueError, UnicodeDecodeError) as exc:
        _note("UNKNOWN: cannot read the preferences header file: %s" % exc)
        return UNKNOWN
    headers["Content-Type"] = "application/json"
    body = json.dumps({PREF_KEY: bool(value)}).encode()
    status, answer = _request("PUT", url, headers, body=body, timeout=20)
    return _pref_from(status, answer, "PUT /api/v1/users/me/preferences", url)


# ---------------------------------------------------------------- files
def _write_private(path, text):
    """Write `text` to `path` as a 0600 file, atomically."""
    d = os.path.dirname(os.path.abspath(path))
    os.makedirs(d, mode=0o700, exist_ok=True)
    fd, tmp = tempfile.mkstemp(dir=d, prefix=".copilot-", suffix=".tmp")  # mkstemp creates it 0600
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            f.write(text)
        os.chmod(tmp, 0o600)
        os.replace(tmp, path)
    except BaseException:
        with contextlib.suppress(OSError):
            os.unlink(tmp)
        raise


def _remove(path):
    """Delete a file; True when it is gone afterwards."""
    try:
        os.unlink(path)
    except FileNotFoundError:
        pass
    except OSError as exc:
        _note("could not delete %s: %s" % (path, exc))
        return False
    return True


def fresh_state():
    return {"copilot_wrote": 0, "copilot_skip": [], "before_tabs": [], "our_tabs": []}


def load_state(path):
    """The run state, or None when the file is absent, unreadable or malformed."""
    try:
        with open(path, encoding="utf-8") as f:
            st = json.load(f)  # envelope-ok: this helper's own state file, not a fleet door
    except (OSError, ValueError, UnicodeDecodeError):
        return None
    if not isinstance(st, dict) or st.get("copilot_wrote") not in (0, 1):
        return None
    for key in ("copilot_skip", "before_tabs", "our_tabs"):
        if not _id_list(st.get(key)):
            return None
    return {k: st[k] for k in fresh_state()}


def save_state(path, st):
    _write_private(path, json.dumps(st, sort_keys=True) + "\n")


def duty_live(path):
    try:
        return os.path.getsize(path) > 0
    except OSError:
        return False


def duty_fresh(path):
    """True when the duty file parses and was written under 24 h ago."""
    try:
        with open(path, encoding="utf-8") as f:
            duty = json.load(f)  # envelope-ok: this run's own duty file, not a fleet door
        written = dt.datetime.strptime(duty["written_at"], STAMP).replace(tzinfo=dt.timezone.utc)
    except (OSError, ValueError, KeyError, TypeError, UnicodeDecodeError):
        return False
    return (CLOCK.utcnow() - written).total_seconds() < DUTY_MAX_AGE_S


def write_duty(path, account_sha):
    _write_private(path, json.dumps({"account_sha": account_sha, "restore_to": False,
                                     "written_at": CLOCK.utcnow().strftime(STAMP)}) + "\n")


# ---------------------------------------------------------------- subcommands
def _emit(line, code):
    print(line)
    return code


def cmd_tabs(a):
    tabs = read_tabs(a.health_url, a.auth_header_file, a.door)
    if tabs is None:
        return _emit(UNKNOWN, 3)
    return _emit(",".join(tabs), 0)


def cmd_gate_probe(a):
    verdict = gate_probe(a.health_url)
    return _emit(verdict, 0 if verdict == "GATED" else 1)


def cmd_reset(a):
    return _emit("RESET", 0) if _remove(a.state) else _emit("RESET_FAILED:state_not_removed", 1)


def cmd_arm(a):
    st = load_state(a.state) or fresh_state()  # `reset` cleared it if this is a NEW run
    if _MUTANT == "relaunch_forgets_state":
        st = fresh_state()
    if not duty_live(a.duty):
        # No live duty: a write record in the state file is stale (the restore
        # deletes both files together). The tabs this run took stay excluded,
        # so a relaunch after ALREADY_ON still never takes its own first tab.
        st["copilot_wrote"], st["copilot_skip"] = 0, []
    wrote_earlier = st["copilot_wrote"] == 1

    def stop(reason):
        if wrote_earlier and _MUTANT != "relaunch_nothing_written":
            # This run wrote the preference before (a relaunch): the command must restore.
            return _emit("ARM_FAILED:%s wrote_earlier=1" % reason, 1)
        if not duty_live(a.duty):
            _remove(a.state)  # nothing written and nothing owed: leave no state behind
        return _emit("NOTHING_WRITTEN:%s" % reason, 1)

    if _MUTANT == "pref_before_tabs":
        write_pref(a.pref_url, a.pref_auth_header_file, True)
    gate = gate_probe(a.health_url)
    if gate != "GATED":
        return stop("ungated:" + gate.split(":", 1)[1])
    before = read_tabs(a.health_url, a.relay_auth_header_file, a.door)  # BEFORE any write (invariant 2)
    if before is None:
        return stop("tabs_unknown")
    st["before_tabs"] = before
    try:
        save_state(a.state, st)
    except OSError as exc:
        _note("could not write the state file %s: %s" % (a.state, exc))
        return stop("state_unwritable")
    before_s = ",".join(before)
    pref = read_pref(a.pref_url, a.pref_auth_header_file)
    if pref == "true":
        if wrote_earlier:  # a relaunch: this run's own earlier write stands
            return _emit("ARMED wrote=1 before=%s" % before_s, 0)
        return _emit("ALREADY_ON before=%s" % before_s, 0)
    if pref != "false":
        return stop("pref_unknown")
    early_put = None
    if _MUTANT == "duty_after_pref":  # the swap the order rule forbids: preference first
        early_put = write_pref(a.pref_url, a.pref_auth_header_file, True)
    try:
        write_duty(a.duty, a.account_sha)  # the duty is recorded BEFORE the preference write
    except OSError as exc:
        _note("could not write the duty file %s: %s" % (a.duty, exc))
        return stop("duty_unwritable")
    if not wrote_earlier:  # copilot_skip is never re-read by a relaunch (invariant 3)
        st["copilot_wrote"] = 1
        st["copilot_skip"] = before
    try:
        save_state(a.state, st)
    except OSError as exc:
        _note("could not write the state file %s: %s" % (a.state, exc))
        # The duty is written but the preference is not: the restore that follows
        # reads false and settles DUTY_MET.
        return _emit("ARM_FAILED:state_unwritable duty_only=1", 1)
    put = early_put if early_put is not None else write_pref(a.pref_url, a.pref_auth_header_file, True)
    after = read_pref(a.pref_url, a.pref_auth_header_file)
    if after != "true":
        return _emit("ARM_FAILED:not_confirmed write=%s readback=%s" % (put, after), 1)
    return _emit("ARMED wrote=1 before=%s" % before_s, 0)


def cmd_capture(a):
    st = load_state(a.state)
    if st is None:
        _note("UNKNOWN: no readable state file at %s (run `arm` first)" % a.state)
        return _emit(UNKNOWN, 3)
    exclude = set(st["before_tabs"]) | set(st["our_tabs"])  # a relaunch's earlier tab is not new

    def new_tab():
        tabs = read_tabs(a.health_url, a.auth_header_file, a.door)
        if tabs is None:
            return UNKNOWN
        new = [t for t in tabs if t not in exclude]
        if len(new) == 1:
            return new[0]
        return "AMBIGUOUS:" + ",".join(new) if new else ""

    def keep(tab):  # every tab this run saw as its own is recorded, so the restore never defers on it
        if tab not in st["our_tabs"]:
            st["our_tabs"].append(tab)
            try:
                save_state(a.state, st)
            except OSError as exc:
                _note("could not record tab %s in %s: %s" % (tab, a.state, exc))

    pick = ""
    poll_end = CLOCK.now() + a.poll
    while CLOCK.now() < poll_end:
        pick = new_tab()
        if pick in ("", UNKNOWN):
            CLOCK.sleep(2)
        else:
            break
    seen, tab, race, confirm_read = "", "", "", False
    if pick.startswith("AMBIGUOUS:"):
        race = pick
    elif pick not in ("", UNKNOWN):
        # The confirm is a WINDOW: a read at or past confirm-from showing the same
        # single new tab takes it; a different or second new tab is AMBIGUOUS.
        seen = pick
        start = CLOCK.now()
        confirm_from, confirm_end = start + a.confirm_from, start + a.confirm_end
        while CLOCK.now() < confirm_end:
            CLOCK.sleep(5 if CLOCK.now() < confirm_from else 2)
            again = new_tab()
            late = CLOCK.now() >= confirm_from
            if again != UNKNOWN and late:
                confirm_read = True
            if again == seen:
                if late:
                    tab = seen
                    break
            elif again.startswith("AMBIGUOUS:"):
                race = again
                break
            elif again not in ("", UNKNOWN):
                race = "AMBIGUOUS:%s,%s" % (seen, again)
                break
            if late and _MUTANT == "single_confirm_read":
                break
    if tab:
        keep(tab)
        return _emit("TAB " + tab, 0)
    if race:
        return _emit(race, 1)
    if seen:
        keep(seen)  # under ONE RUN PER ACCOUNT the only new tab is ours
        if not confirm_read:
            return _emit("UNKNOWN seen=" + seen, 3)
        return _emit("NOT_SEEN_AGAIN " + seen, 1)
    if pick == UNKNOWN:
        return _emit(UNKNOWN, 3)
    return _emit("NONE", 1)


def cmd_restore(a):
    if not duty_live(a.duty):
        _remove(a.state)
        return _emit("NO_DUTY", 0)
    kept = " duty kept at %s" % a.duty
    if read_pref(a.pref_url, a.pref_auth_header_file) == "false":
        _remove(a.duty)
        _remove(a.state)
        return _emit("DUTY_MET", 0)
    # Before WRITING false: a duty older than 24 h is reported, never acted on.
    if not duty_fresh(a.duty):
        return _emit("NOT_ATTEMPTED:stale_or_unreadable" + kept, 1)
    tabs = read_tabs(a.health_url, a.relay_auth_header_file, a.door)
    if tabs is None:  # an unreadable list may hide a live tab
        return _emit("DEFERRED:tabs_unknown" + kept, 3)
    st = load_state(a.state) or fresh_state()
    skip = set() if _MUTANT == "drop_our_tabs" else set(st["our_tabs"])
    if st["copilot_wrote"] == 1 and _MUTANT != "drop_copilot_skip":
        # The preference read false before this run's write, so a pre-launch tab
        # is a zombie or lasts only to its next preference refetch.
        skip |= set(st["copilot_skip"])
    others = [t for t in tabs if t not in skip]
    if others:
        return _emit("DEFERRED:other_tabs=%s%s" % (",".join(others), kept), 1)
    put = write_pref(a.pref_url, a.pref_auth_header_file, False)
    after = read_pref(a.pref_url, a.pref_auth_header_file)  # the read-back decides
    if after == "false":
        _remove(a.duty)
        _remove(a.state)
        return _emit("RESTORED", 0)
    return _emit("NOT_CONFIRMED write=%s readback=%s%s" % (put, after, kept), 1)


def build_parser():
    ap = argparse.ArgumentParser(prog="copilot-tab-duty.py", description=__doc__.split("\n", 1)[0])
    sub = ap.add_subparsers(dest="cmd", required=True)

    def door(p, default):
        p.add_argument("--door", default=default, help="the door label UNKNOWN lines name")

    p = sub.add_parser("tabs")
    p.add_argument("--health-url", required=True)
    p.add_argument("--auth-header-file", required=True)
    door(p, "relay-health")
    p.set_defaults(fn=cmd_tabs)

    p = sub.add_parser("gate-probe")
    p.add_argument("--health-url", required=True)
    p.set_defaults(fn=cmd_gate_probe)

    p = sub.add_parser("reset")
    p.add_argument("--state", required=True)
    p.set_defaults(fn=cmd_reset)

    p = sub.add_parser("arm")
    for flag in ("--state", "--duty", "--account-sha", "--health-url", "--relay-auth-header-file",
                 "--pref-url", "--pref-auth-header-file"):
        p.add_argument(flag, required=True)
    door(p, "relay-health")
    p.set_defaults(fn=cmd_arm)

    p = sub.add_parser("capture")
    for flag in ("--state", "--health-url", "--auth-header-file"):
        p.add_argument(flag, required=True)
    p.add_argument("--poll", type=float, default=60)
    p.add_argument("--confirm-from", type=float, default=30)
    p.add_argument("--confirm-end", type=float, default=90)
    door(p, "relay-health")
    p.set_defaults(fn=cmd_capture)

    p = sub.add_parser("restore")
    for flag in ("--state", "--duty", "--pref-url", "--pref-auth-header-file", "--health-url",
                 "--relay-auth-header-file"):
        p.add_argument(flag, required=True)
    door(p, "relay-health")
    p.set_defaults(fn=cmd_restore)
    return ap


def run(argv):
    a = build_parser().parse_args(argv)
    if a.cmd in ("arm", "capture", "restore") and getattr(a, "account_sha", "x") == "":
        return _emit("NOTHING_WRITTEN:no_account_sha", 1)
    return a.fn(a)


# ---------------------------------------------------------------- selftest
class FakeClock:
    def __init__(self):
        self.t = 0.0
        self.base = dt.datetime(2026, 11, 29, 12, 0, 0, tzinfo=dt.timezone.utc)

    def now(self):
        return self.t

    def sleep(self, seconds):
        self.t += seconds

    def utcnow(self):
        return self.base + dt.timedelta(seconds=self.t)


class Scenario:
    """What the fake relay and the fake preferences door answer."""

    def __init__(self, tabs=None, gate=401, pref=False, put_applies=True, pref_body=None, health=None,
                 short=False):
        self.tabs = tabs if tabs is not None else (lambda t: [])
        self.gate = gate
        self.pref = pref
        self.put_applies = put_applies
        self.pref_body = pref_body
        self.health = health  # (status, raw body) overriding the tab answer
        self.short = short  # declare a Content-Length longer than the body sent (a truncated answer)
        self.puts = []
        self.duty_probe = None  # the duty path, so a PUT can record whether the duty existed
        self.duty_at_put = []
        self.pref_gets = 0
        self.tab_reads = 0


def _serve(state):
    class H(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def _send(self, code, body):
            data = body if isinstance(body, bytes) else json.dumps(body).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data) + (100 if state["sc"].short else 0)))
            self.end_headers()
            self.wfile.write(data)

        def do_GET(self):
            sc = state["sc"]
            if self.path == "/health":
                if not self.headers.get("Authorization"):
                    return self._send(sc.gate, {"error": "unauthenticated"})
                sc.tab_reads += 1
                if sc.health is not None:
                    return self._send(*sc.health)
                tabs = sc.tabs(CLOCK.now())
                if isinstance(tabs, tuple):
                    return self._send(*tabs)
                if tabs is None:
                    return self._send(200, {"success": True, "data": {"connectedTabs": None,
                                                                       "parkedTabs": [], "wsClientIds": []}})
                return self._send(200, {"success": True, "data": {"connectedTabs": tabs, "parkedTabs": [],
                                                                   "wsClientIds": []}})
            if self.path == "/prefs":
                sc.pref_gets += 1
                if sc.pref_body is not None:
                    return self._send(200, sc.pref_body)
                return self._send(200, {PREF_KEY: sc.pref, "theme": "dark"})
            return self._send(404, {"error": "no route"})

        def do_PUT(self):
            sc = state["sc"]
            n = int(self.headers.get("Content-Length") or 0)
            want = json.loads(self.rfile.read(n) or b"{}").get(PREF_KEY)  # envelope-ok: the fake door parsing its own request
            sc.puts.append(want)
            if sc.duty_probe:
                sc.duty_at_put.append(os.path.exists(sc.duty_probe))
            if sc.put_applies:
                sc.pref = want
            return self._send(200, {PREF_KEY: sc.pref})

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv


def selftest():
    global CLOCK, _MUTANT, _OPENER
    real_clock, real_opener = CLOCK, _OPENER
    _OPENER = urllib.request.build_opener(_NoRedirect, urllib.request.ProxyHandler({}))
    shared = {"sc": Scenario()}
    srv = _serve(shared)
    base = "http://127.0.0.1:%d" % srv.server_address[1]
    health, prefs = base + "/health", base + "/prefs"
    with socket.socket() as s:  # a port with nothing listening: "no answer"
        s.bind(("127.0.0.1", 0))
        dead = "http://127.0.0.1:%d/health" % s.getsockname()[1]

    class Ctx:
        def __init__(self, sc):
            shared["sc"] = sc
            self.sc = sc
            self.dir = tempfile.mkdtemp(prefix="copilot-tab-duty-selftest-")
            self.state = os.path.join(self.dir, "copilot-state-abc.json")
            self.duty = os.path.join(self.dir, "copilot-restore-abc.json")
            self.hdr = os.path.join(self.dir, "hdr")
            sc.duty_probe = self.duty
            with open(self.hdr, "w", encoding="utf-8") as f:
                f.write("Authorization: Bearer tok\n")

        def call(self, *argv):
            out, err = io.StringIO(), io.StringIO()
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                rc = run(list(argv))
            return rc, out.getvalue().strip()

        def arm(self):
            return self.call("arm", "--state", self.state, "--duty", self.duty, "--account-sha", "abc",
                             "--health-url", health, "--relay-auth-header-file", self.hdr,
                             "--pref-url", prefs, "--pref-auth-header-file", self.hdr)

        def capture(self):
            return self.call("capture", "--state", self.state, "--health-url", health,
                             "--auth-header-file", self.hdr)

        def restore(self):
            return self.call("restore", "--state", self.state, "--duty", self.duty, "--pref-url", prefs,
                             "--pref-auth-header-file", self.hdr, "--health-url", health,
                             "--relay-auth-header-file", self.hdr)

        def put_state(self, **kw):
            st = fresh_state()
            st.update(kw)
            save_state(self.state, st)

        def put_duty(self, age_s=60):
            stamp = (CLOCK.utcnow() - dt.timedelta(seconds=age_s)).strftime(STAMP)
            with open(self.duty, "w", encoding="utf-8") as f:
                f.write(json.dumps({"account_sha": "abc", "restore_to": False, "written_at": stamp}))

        def st(self):
            return load_state(self.state)

        def done(self):
            shutil.rmtree(self.dir, ignore_errors=True)

    def eq(got, want, what):
        if got != want:
            raise AssertionError("%s: got %r, want %r" % (what, got, want))

    def after(t0, ids, until=None):
        """A relay answer: [] before t0 (relative to the case's start), `ids` from then on."""
        start = CLOCK.now()

        def f(t):
            rel = t - start
            return ids if rel >= t0 and (until is None or rel < until) else []
        return f

    cases = []

    def case(fn):
        cases.append(fn)
        return fn

    def tabs_case(name, sc, want, rc):
        def fn():
            c = Ctx(sc)
            try:
                eq(c.call("tabs", "--health-url", health, "--auth-header-file", c.hdr), (rc, want), name)
            finally:
                c.done()
        fn.__name__ = name
        cases.append(fn)

    # ---- tabs: only three lists of str read; everything else is UNKNOWN (invariant 1)
    tabs_case("tabs_three_lists", Scenario(health=(200, {"data": {"connectedTabs": ["a", "b"],
                                                                  "parkedTabs": ["b"], "wsClientIds": ["c"]}})),
              "a,b,c", 0)
    tabs_case("tabs_empty_lists", Scenario(tabs=lambda t: []), "", 0)
    tabs_case("tabs_null_is_unknown", Scenario(tabs=lambda t: None), UNKNOWN, 3)
    tabs_case("tabs_absent_key_is_unknown",
              Scenario(health=(200, {"data": {"connectedTabs": [], "wsClientIds": []}})), UNKNOWN, 3)
    tabs_case("tabs_non_list_is_unknown",
              Scenario(health=(200, {"data": {"connectedTabs": "a", "parkedTabs": [], "wsClientIds": []}})),
              UNKNOWN, 3)
    tabs_case("tabs_non_str_ids_are_unknown",
              Scenario(health=(200, {"data": {"connectedTabs": [1], "parkedTabs": [], "wsClientIds": []}})),
              UNKNOWN, 3)
    tabs_case("tabs_non_json_is_unknown", Scenario(health=(200, b"<html>")), UNKNOWN, 3)
    tabs_case("tabs_truncated_answer_is_unknown",
              Scenario(health=(200, {"data": {"connectedTabs": []}}), short=True), UNKNOWN, 3)
    tabs_case("tabs_truncated_error_answer_is_unknown",
              Scenario(health=(500, {"error": "x"}), short=True), UNKNOWN, 3)
    tabs_case("tabs_http_error_is_unknown", Scenario(health=(500, {"data": {"connectedTabs": [],
                                                                           "parkedTabs": [],
                                                                           "wsClientIds": []}})), UNKNOWN, 3)

    @case
    def tabs_unreadable_header_is_unknown():
        c = Ctx(Scenario())
        try:
            eq(c.call("tabs", "--health-url", health, "--auth-header-file", c.hdr + ".missing"),
               (3, UNKNOWN), "missing header file")
        finally:
            c.done()

    @case
    def gate_probe_verdicts():
        c = Ctx(Scenario(gate=401))
        try:
            eq(c.call("gate-probe", "--health-url", health), (0, "GATED"), "401")
            c.sc.gate = 200
            eq(c.call("gate-probe", "--health-url", health), (1, "UNGATED:200"), "200")
        finally:
            c.done()

    @case
    def gate_probe_no_answer():
        c = Ctx(Scenario())
        try:
            eq(c.call("gate-probe", "--health-url", dead), (1, "UNGATED:000"), "no answer")
        finally:
            c.done()
    gate_probe_no_answer.base_only = True  # a refused connect costs ~2 s on Windows; once is enough

    # ---- arm
    @case
    def arm_unwritable_duty_writes_no_preference():
        c = Ctx(Scenario(tabs=lambda t: ["x"], pref=False))
        try:
            os.makedirs(c.duty)  # a directory where the duty file belongs: write_duty fails
            eq(c.arm(), (1, "NOTHING_WRITTEN:duty_unwritable"), "arm stops before the write")
            eq(c.sc.puts, [], "no preference PUT")
        finally:
            c.done()

    @case
    def arm_first_run_writes_duty_then_pref():
        c = Ctx(Scenario(tabs=lambda t: ["x"], pref=False))
        try:
            eq(c.arm(), (0, "ARMED wrote=1 before=x"), "arm")
            eq(c.sc.duty_at_put, [True], "the duty file existed when the preference was written")
            eq(c.sc.puts, [True], "one PUT true")
            with open(c.duty, encoding="utf-8") as f:
                duty = json.load(f)  # envelope-ok: the selftest's own duty file
            eq(sorted(duty), ["account_sha", "restore_to", "written_at"], "D2 duty schema")
            eq((duty["account_sha"], duty["restore_to"]), ("abc", False), "duty values")
            eq(c.st(), {"copilot_wrote": 1, "copilot_skip": ["x"], "before_tabs": ["x"], "our_tabs": []}, "state")
            if os.name == "posix":
                eq(oct(os.stat(c.state).st_mode & 0o777), oct(0o600), "state mode")
                eq(oct(os.stat(c.duty).st_mode & 0o777), oct(0o600), "duty mode")
        finally:
            c.done()

    @case
    def arm_already_on_writes_nothing():
        c = Ctx(Scenario(tabs=lambda t: ["x"], pref=True))
        try:
            eq(c.arm(), (0, "ALREADY_ON before=x"), "arm")
            eq((c.sc.puts, os.path.exists(c.duty)), ([], False), "no write, no duty")
            eq(c.st()["copilot_wrote"], 0, "state wrote")
        finally:
            c.done()

    @case
    def arm_tabs_unknown_writes_nothing():
        c = Ctx(Scenario(tabs=lambda t: None, pref=False))
        try:
            eq(c.arm(), (1, "NOTHING_WRITTEN:tabs_unknown"), "arm")
            eq((c.sc.puts, os.path.exists(c.duty), os.path.exists(c.state)), ([], False, False),
               "nothing written (no PUT, no duty, no state)")
        finally:
            c.done()

    @case
    def arm_ungated_writes_nothing():
        c = Ctx(Scenario(tabs=lambda t: [], gate=200, pref=False))
        try:
            eq(c.arm(), (1, "NOTHING_WRITTEN:ungated:200"), "arm")
            eq((c.sc.puts, c.sc.tab_reads), ([], 0), "no PUT, no tab read")
        finally:
            c.done()

    @case
    def arm_pref_unknown_writes_nothing():
        c = Ctx(Scenario(tabs=lambda t: [], pref_body={"theme": "dark"}))
        try:
            eq(c.arm(), (1, "NOTHING_WRITTEN:pref_unknown"), "arm")
            eq((c.sc.puts, os.path.exists(c.duty)), ([], False), "no write")
        finally:
            c.done()

    @case
    def arm_refused_write_is_reported():
        c = Ctx(Scenario(tabs=lambda t: [], pref=False, put_applies=False))
        try:
            eq(c.arm(), (1, "ARM_FAILED:not_confirmed write=false readback=false"), "arm")
            eq(duty_live(c.duty), True, "duty kept for the restore")
        finally:
            c.done()

    @case
    def arm_relaunch_keeps_copilot_skip():
        c = Ctx(Scenario(tabs=lambda t: ["x", "t1", "y"], pref=True))
        try:
            c.put_duty()
            c.put_state(copilot_wrote=1, copilot_skip=["x"], before_tabs=["x"], our_tabs=["t1"])
            eq(c.arm(), (0, "ARMED wrote=1 before=x,t1,y"), "relaunch arm")
            eq(c.st(), {"copilot_wrote": 1, "copilot_skip": ["x"], "before_tabs": ["x", "t1", "y"],
                        "our_tabs": ["t1"]}, "skip unchanged, our_tabs kept")
            c.sc.pref = False  # turned off since: written again, skip still unchanged
            eq(c.arm(), (0, "ARMED wrote=1 before=x,t1,y"), "relaunch re-write")
            eq(c.st()["copilot_skip"], ["x"], "skip unchanged after a re-write")
        finally:
            c.done()

    @case
    def arm_relaunch_stop_is_arm_failed():
        c = Ctx(Scenario(tabs=lambda t: [], gate=200, pref=True))
        try:
            c.put_duty()
            c.put_state(copilot_wrote=1, copilot_skip=["x"])
            eq(c.arm(), (1, "ARM_FAILED:ungated:200 wrote_earlier=1"), "ungated relaunch")
            c.sc.gate, c.sc.tabs = 401, (lambda t: None)
            eq(c.arm(), (1, "ARM_FAILED:tabs_unknown wrote_earlier=1"), "tabs-unknown relaunch")
            c.sc.tabs, c.sc.pref_body = (lambda t: []), {"x": 1}
            eq(c.arm(), (1, "ARM_FAILED:pref_unknown wrote_earlier=1"), "pref-unknown relaunch")
            eq(c.st()["copilot_wrote"], 1, "state survives the failed relaunch")
        finally:
            c.done()

    @case
    def arm_state_without_duty_is_stale():
        c = Ctx(Scenario(tabs=lambda t: [], pref=True))
        try:
            c.put_state(copilot_wrote=1, copilot_skip=["old"], our_tabs=["old"])
            eq(c.arm(), (0, "ALREADY_ON before="), "stale write record ignored")
            eq(c.st(), {"copilot_wrote": 0, "copilot_skip": [], "before_tabs": [], "our_tabs": ["old"]},
               "write record reset, our_tabs kept")
        finally:
            c.done()

    @case
    def relaunch_after_already_on_excludes_the_first_tab():
        c = Ctx(Scenario(tabs=lambda t: ["t1"], pref=True))
        try:
            eq(c.arm(), (0, "ALREADY_ON before=t1"), "first arm")
            c.put_state(copilot_wrote=0, before_tabs=["x"], our_tabs=["t1"])  # the first launch took t1
            c.sc.tabs = lambda t: []  # this sample misses the killed tab's lingering stream
            eq(c.arm(), (0, "ALREADY_ON before="), "relaunch arm")
            eq(c.st()["our_tabs"], ["t1"], "our_tabs survive the relaunch arm")
            c.sc.tabs = lambda t: ["t1", "t2"]
            eq(c.capture(), (0, "TAB t2"), "the first launch's lingering tab is not new")
        finally:
            c.done()

    @case
    def reset_removes_state():
        c = Ctx(Scenario())
        try:
            c.put_state(copilot_wrote=1)
            eq(c.call("reset", "--state", c.state), (0, "RESET"), "reset")
            eq(os.path.exists(c.state), False, "state gone")
            eq(c.call("reset", "--state", c.state), (0, "RESET"), "reset is idempotent")
        finally:
            c.done()

    # ---- capture (the clock is fake: 60 s of polling and a 90 s window run instantly)
    def capture_case(name, tabs_fn, want, rc, our=None, before=(), our_before=()):
        def fn():
            c = Ctx(Scenario(tabs=tabs_fn()))
            try:
                c.put_state(copilot_wrote=1, before_tabs=list(before), our_tabs=list(our_before))
                eq(c.capture(), (rc, want), name)
                if our is not None:
                    eq(c.st()["our_tabs"], our, name + " our_tabs")
            finally:
                c.done()
        fn.__name__ = name
        cases.append(fn)

    capture_case("capture_takes_the_one_new_tab", lambda: after(10, ["t1"]), "TAB t1", 0, our=["t1"])
    capture_case("capture_excludes_before_tabs", lambda: after(0, ["x", "t1"]), "TAB t1", 0, before=["x"])
    capture_case("capture_relaunch_excludes_our_earlier_tab", lambda: after(0, ["t1", "t2"]), "TAB t2", 0,
                 our=["t1", "t2"], our_before=["t1"])
    capture_case("capture_two_new_tabs_is_ambiguous", lambda: after(10, ["t1", "t2"]), "AMBIGUOUS:t1,t2", 1,
                 our=[])
    capture_case("capture_second_tab_in_window_is_ambiguous",
                 lambda: (lambda f, g: (lambda t: f(t) + g(t)))(after(10, ["t1"]), after(40, ["t2"])),
                 "AMBIGUOUS:t1,t2", 1, our=[])
    capture_case("capture_none_seen", lambda: after(999, ["t1"]), "NONE", 1, our=[])
    capture_case("capture_not_seen_again", lambda: after(10, ["t1"], until=11), "NOT_SEEN_AGAIN t1", 1,
                 our=["t1"])

    @case
    def capture_confirm_reads_unknown():
        c = Ctx(Scenario())
        try:
            start = CLOCK.now()
            c.sc.tabs = lambda t: ["t1"] if t - start < 12 else None
            c.put_state()
            eq(c.capture(), (3, "UNKNOWN seen=t1"), "confirm window unreadable")
            eq(c.st()["our_tabs"], ["t1"], "the seen tab is recorded")
        finally:
            c.done()

    @case
    def capture_poll_unknown():
        c = Ctx(Scenario(tabs=lambda t: None))
        try:
            c.put_state()
            eq(c.capture(), (3, UNKNOWN), "poll unreadable")
        finally:
            c.done()

    @case
    def capture_window_outlasts_one_missed_sample():
        # Seen at 10 s; the first read past the 30 s mark lands on an instance that
        # does not hold the stream (absent), the next one shows it again.
        c = Ctx(Scenario())
        try:
            start = CLOCK.now()
            c.sc.tabs = lambda t: [] if 40 <= t - start < 41.5 else (["t1"] if t - start >= 10 else [])
            c.put_state()
            eq(c.capture(), (0, "TAB t1"), "one missed sample is not 'not seen again'")
        finally:
            c.done()

    @case
    def capture_without_state_is_unknown():
        c = Ctx(Scenario(tabs=lambda t: ["t1"]))
        try:
            eq(c.capture(), (3, UNKNOWN), "no state file")
        finally:
            c.done()

    # ---- restore
    @case
    def restore_no_duty():
        c = Ctx(Scenario())
        try:
            c.put_state(copilot_wrote=1)
            eq(c.restore(), (0, "NO_DUTY"), "no duty")
            eq((os.path.exists(c.state), c.sc.pref_gets, c.sc.puts), (False, 0, []), "state deleted, no call")
        finally:
            c.done()

    @case
    def restore_duty_met():
        c = Ctx(Scenario(pref=False))
        try:
            c.put_duty()
            c.put_state(copilot_wrote=1)
            eq(c.restore(), (0, "DUTY_MET"), "already false")
            eq((os.path.exists(c.duty), os.path.exists(c.state), c.sc.puts), (False, False, []), "both deleted")
        finally:
            c.done()

    @case
    def restore_stale_duty_not_acted_on():
        c = Ctx(Scenario(pref=True))
        try:
            c.put_duty(age_s=25 * 3600)
            eq(c.restore(), (1, "NOT_ATTEMPTED:stale_or_unreadable duty kept at " + c.duty), "stale")
            eq((c.sc.puts, duty_live(c.duty)), ([], True), "no write, duty kept")
            with open(c.duty, "w", encoding="utf-8") as f:
                f.write("{not json")
            eq(c.restore(), (1, "NOT_ATTEMPTED:stale_or_unreadable duty kept at " + c.duty), "unreadable")
        finally:
            c.done()

    @case
    def restore_tabs_unknown_defers():
        c = Ctx(Scenario(pref=True, tabs=lambda t: None))
        try:
            c.put_duty()
            c.put_state(copilot_wrote=1)
            eq(c.restore(), (3, "DEFERRED:tabs_unknown duty kept at " + c.duty), "unknown defers")
            eq((c.sc.puts, duty_live(c.duty), c.st() is not None), ([], True, True), "nothing written")
        finally:
            c.done()

    @case
    def restore_other_tab_defers():
        c = Ctx(Scenario(pref=True, tabs=lambda t: ["x", "t1", "z"]))
        try:
            c.put_duty()
            c.put_state(copilot_wrote=1, copilot_skip=["x"], our_tabs=["t1"])
            eq(c.restore(), (1, "DEFERRED:other_tabs=z duty kept at " + c.duty), "other tab")
            eq(c.sc.puts, [], "no write")
        finally:
            c.done()

    @case
    def restore_skips_copilot_skip_and_our_tabs():
        c = Ctx(Scenario(pref=True, tabs=lambda t: ["x", "t1"]))
        try:
            c.put_duty()
            c.put_state(copilot_wrote=1, copilot_skip=["x"], our_tabs=["t1"])
            eq(c.restore(), (0, "RESTORED"), "skip = our_tabs + copilot_skip")
            eq((c.sc.pref, os.path.exists(c.duty), os.path.exists(c.state)), (False, False, False),
               "false, both files deleted")
            eq(c.restore(), (0, "NO_DUTY"), "restore is idempotent")
        finally:
            c.done()

    @case
    def restore_copilot_skip_only_when_this_run_wrote():
        c = Ctx(Scenario(pref=True, tabs=lambda t: ["x"]))
        try:
            c.put_duty()
            c.put_state(copilot_wrote=0, copilot_skip=["x"])
            eq(c.restore(), (1, "DEFERRED:other_tabs=x duty kept at " + c.duty), "no write: x is live")
        finally:
            c.done()

    @case
    def restore_refused_write_is_reported():
        c = Ctx(Scenario(pref=True, tabs=lambda t: [], put_applies=False))
        try:
            c.put_duty()
            eq(c.restore(), (1, "NOT_CONFIRMED write=true readback=true duty kept at " + c.duty), "refused")
            eq(duty_live(c.duty), True, "duty kept")
        finally:
            c.done()

    @case
    def end_to_end_arm_capture_restore():
        c = Ctx(Scenario(pref=False))
        try:
            start = CLOCK.now()
            c.sc.tabs = lambda t: ["x"] + (["t1"] if t - start >= 5 else [])
            eq(c.arm(), (0, "ARMED wrote=1 before=x"), "arm")
            eq(c.capture(), (0, "TAB t1"), "capture")
            eq(c.restore(), (0, "RESTORED"), "restore")
            eq((c.sc.pref, c.sc.puts, os.path.exists(c.duty), os.path.exists(c.state)),
               (False, [True, False], False, False), "state-neutral")
        finally:
            c.done()

    def suite(include_base_only):
        passed, failures = 0, []
        for fn in cases:
            if getattr(fn, "base_only", False) and not include_base_only:
                continue
            try:
                fn()
                passed += 1
            except Exception as exc:  # an unexpected raise is a failure, not a crash
                failures.append("%s: %s: %s" % (fn.__name__, type(exc).__name__, exc))
        return passed, failures

    mutants = ("unknown_as_empty", "pref_before_tabs", "drop_copilot_skip", "drop_our_tabs",
               "single_confirm_read", "relaunch_nothing_written", "relaunch_forgets_state",
               "duty_after_pref")
    try:
        CLOCK = FakeClock()
        _MUTANT = None
        passed, failures = suite(True)
        red = []
        for m in mutants:
            _MUTANT = m
            _, mfail = suite(False)
            if mfail:
                red.append(m)
            else:
                failures.append("mutant %s survived: no case went red" % m)
            names = ", ".join(f.split(":", 1)[0] for f in mfail)
            print("mutant %-26s %s" % (m, ("red: %d case(s) failed (%s)" % (len(mfail), names)) if mfail
                                       else "GREEN"))
    finally:
        _MUTANT, CLOCK, _OPENER = None, real_clock, real_opener
        srv.shutdown()
        srv.server_close()
    for f in failures:
        print("FAIL " + f)
    base_failed = len([f for f in failures if not f.startswith("mutant ")])
    print("%d passed, %d failed, %d of %d mutants red" % (passed, base_failed, len(red), len(mutants)))
    return 0 if not failures else 1


def main():
    for stream in (sys.stdout, sys.stderr):  # a piped Windows console is cp1252
        try:
            stream.reconfigure(encoding="utf-8", errors="backslashreplace")
        except (AttributeError, ValueError, OSError):
            pass
    if "--selftest" in sys.argv[1:]:
        return selftest()
    return run(sys.argv[1:])


if __name__ == "__main__":
    sys.exit(main())
