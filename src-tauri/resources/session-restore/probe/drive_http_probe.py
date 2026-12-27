#!/usr/bin/env python3
"""Phase 1 re-probe: what the SHIPPED http-hook carrier delivers, and who posts it.

Plan: `2026-09-20-terminal-session-state-comes-from-events-not-screen-scraping`,
Phase 1. Hand-run only; it never starts, stops or talks to a qontinui runner.
It renders the runner's own `../claude_lifecycle_hooks.json` against a recorder
it serves on a loopback port, spawns ONE throwaway interactive `claude` in a
pseudo-terminal it owns, and closes only that child.

It answers four questions, in the plan's kill order:

  (a) do http hooks from a `--settings` carrier fire, with `allowedHttpHookUrls`
      and `onFailure: continue`;
  (b) which of `PermissionRequest` and `Notification{permission_prompt}` fire
      when another hook answers `allow`, and when none does;
  (c) which key and value `StopFailure` carries;
  (d) does the http caller's pid resolve to the spawned `claude`.

Unlike `drive_probe.py` it runs on Windows. It needs `pyte`, and `pywinpty` on
Windows: `python -m venv <scratch>/venv`, then `pip install pyte pywinpty`.

    drive_http_probe.py <scenario> --claude <path> --out <scratch> --cwd <dir>

Scenarios: `ask` (a permission dialog left open `--dialog-wait` seconds, then
answered), `allow` (a second hook answers the same ask), `fail` (a model name
that does not exist), `dead` (the carrier names a port nothing listens on; does
the turn still complete).

What is written is `recorder.py`'s skeleton and its allow-listed protocol
identifiers, never a payload value. Screens are never written.
"""

import argparse
import json
import os
import re
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import psutil
import pyte

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import recorder  # noqa: E402  (the one projection both drivers share)

COLS, ROWS = 140, 45
ASK = re.compile(r"Do you want to (proceed|make this edit|create)", re.I)
READY = re.compile(r"for shortcuts|bypass permissions|for agents|mode on", re.I)
TRUST = re.compile(r"Yes, I trust this folder", re.I)


def peer_pid(port, server_port):
    """The pid owning the client end `127.0.0.1:port`, or None."""
    for conn in psutil.net_connections(kind="tcp"):
        if conn.laddr and conn.raddr and conn.laddr.port == port and conn.raddr.port == server_port:
            return conn.pid
    return None


def relation(pid, root_pid):
    """How `pid` relates to the spawned child: self, descendant, other, unknown."""
    if pid is None:
        return "unknown"
    if pid == root_pid:
        return "self"
    try:
        if any(p.pid == root_pid for p in psutil.Process(pid).parents()):
            return "descendant"
    except psutil.Error:
        return "unknown"
    return "other"


class Recorder:
    def __init__(self, path):
        self.path, self.child, self.rows = path, None, []
        self.lock = threading.Lock()
        outer = self

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self):  # noqa: N802
                began = time.time()
                pid = peer_pid(self.client_address[1], self.server.server_address[1])
                body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
                try:
                    payload = json.loads(body)
                except ValueError:
                    payload = None
                name = None
                if pid is not None:
                    try:
                        name = psutil.Process(pid).name()
                    except psutil.Error:
                        name = None
                outer.add({
                    "mode": "http",
                    "event": payload.get("hook_event_name") if isinstance(payload, dict) else None,
                    "route": self.path,
                    "ts": began,
                    "bytes": len(body),
                    "terminal_header": self.headers.get("X-Qontinui-Terminal") == "probe-terminal",
                    "peer": relation(pid, outer.child),
                    "peer_image": name,
                    "keys": recorder.skeleton(payload),
                    "enums": recorder.enums(payload),
                })
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", "2")
                self.end_headers()
                self.wfile.write(b"{}")

            def log_message(self, *_args):
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.server.server_address[1]
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def add(self, row):
        with self.lock:
            self.rows.append(row)
            with open(self.path, "a", encoding="utf-8") as handle:
                handle.write(json.dumps(row, sort_keys=True) + "\n")

    def seen(self, *events):
        with self.lock:
            return any(r.get("enums", {}).get("hook_event_name") in events for r in self.rows)


class Pty:
    """One child in a pseudo-terminal, on Windows (ConPTY) or POSIX."""

    def __init__(self, argv, env, cwd):
        self.screen = pyte.Screen(COLS, ROWS)
        self.stream = pyte.Stream(self.screen)
        self.lock = threading.Lock()
        if os.name == "nt":
            from winpty import PtyProcess
        else:
            from ptyprocess import PtyProcessUnicode as PtyProcess
        self.proc = PtyProcess.spawn(argv, cwd=cwd, env=env, dimensions=(ROWS, COLS))
        self.pid = self.proc.pid
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        while True:
            try:
                data = self.proc.read(4096)
            except (EOFError, OSError):
                return
            with self.lock:
                self.stream.feed(data)

    def text(self):
        with self.lock:
            return "\n".join(self.screen.display)

    def wait(self, rx, seconds):
        end = time.time() + seconds
        while time.time() < end:
            if rx.search(self.text()):
                return True
            time.sleep(0.25)
        return False

    def line(self, text):
        self.proc.write(text)
        time.sleep(0.8)
        self.proc.write("\r")

    def close(self):
        self.line("/exit")
        for _ in range(60):
            if not self.proc.isalive():
                return "exited"
            time.sleep(0.25)
        self.proc.terminate(force=True)  # only the child this driver spawned
        return "terminated"


def settings_file(out, port, allow):
    with open(os.path.join(HERE, "..", "claude_lifecycle_hooks.json"), encoding="utf-8") as handle:
        settings = json.loads(handle.read().replace("@@RUNNER_API_PORT@@", str(port)))
    if allow:
        script = os.path.join(out, "allow.py")
        with open(script, "w", encoding="utf-8") as handle:
            handle.write(
                "import json, sys\nsys.stdin.read()\n"
                "print(json.dumps({'hookSpecificOutput': {'hookEventName': 'PermissionRequest', 'decision': {'behavior': 'allow'}}}))\n"
            )
        command = '"%s" "%s"' % (sys.executable.replace(os.sep, "/"), script.replace(os.sep, "/"))
        settings["hooks"]["PermissionRequest"].append({"hooks": [{"type": "command", "command": command}]})
    path = os.path.join(out, "settings-%d.json" % port)
    with open(path, "w", encoding="utf-8") as handle:
        json.dump(settings, handle, indent=2)
    return path


def child_env():
    # Strip the hosting session's child markers; the account (CLAUDE_CONFIG_DIR)
    # is kept, because a hook payload needs a real model turn.
    keep = {k: v for k, v in os.environ.items() if not (k in ("CLAUDECODE", "CLAUDE_PID", "CLAUDE_EFFORT") or k.startswith("CLAUDE_CODE_"))}
    keep["QONTINUI_TERMINAL_ID"] = "probe-terminal"
    keep["DISABLE_AUTOUPDATER"] = "1"
    return keep


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("scenario", choices=("ask", "allow", "fail", "dead"))
    parser.add_argument("--claude", required=True)
    parser.add_argument("--out", required=True)
    parser.add_argument("--cwd", required=True)
    parser.add_argument("--dialog-wait", type=float, default=9.0)
    args = parser.parse_args()
    os.makedirs(args.out, exist_ok=True)
    os.makedirs(args.cwd, exist_ok=True)

    rec = Recorder(os.path.join(args.out, "http-%s.jsonl" % args.scenario))
    version = subprocess.run([args.claude, "--version"], capture_output=True, text=True, check=False).stdout.strip()
    rec.add({"mode": "driver", "what": "start", "scenario": args.scenario, "cli": version, "os": sys.platform, "ts": time.time()})
    model = "no-such-model-probe" if args.scenario == "fail" else "haiku"
    # The account's own default may be `auto`, which never shows the dialog the
    # `ask` and `allow` scenarios are about.
    argv = [args.claude, "--model", model, "--permission-mode", "default", "--strict-mcp-config", "--settings", settings_file(args.out, 1 if args.scenario == "dead" else rec.port, args.scenario == "allow")]
    pty = Pty(argv, child_env(), args.cwd)
    rec.child = pty.pid
    try:
        if pty.wait(TRUST, 12):
            pty.proc.write("\x1b[B")
            time.sleep(0.5)
            pty.proc.write("\r")
        rec.add({"mode": "driver", "what": "ready", "ok": pty.wait(READY, 40), "ts": time.time()})
        time.sleep(2)
        marker = "probe-%s-%d.txt" % (args.scenario, int(time.time()))
        pty.line("Reply with the word ok." if args.scenario == "fail" else "Use the Write tool once to create the file %s containing the word hi. Then reply done." % marker)
        written = os.path.join(args.cwd, marker)
        end, answered = time.time() + 120, False
        while time.time() < end and not rec.seen("Stop", "StopFailure") and not (args.scenario == "dead" and os.path.exists(written)):
            if not answered and ASK.search(pty.text()):
                rec.add({"mode": "driver", "what": "dialog-on-screen", "ts": time.time()})
                if args.scenario in ("ask", "dead"):
                    time.sleep(args.dialog_wait if args.scenario == "ask" else 1)
                    rec.add({"mode": "driver", "what": "dialog-answered", "ts": time.time()})
                    pty.proc.write("\r")
                answered = True
            time.sleep(0.2)
        time.sleep(3)
        rec.add({"mode": "driver", "what": "file-written", "ok": os.path.exists(written), "ts": time.time()})
    finally:
        rec.add({"mode": "driver", "what": "close", "how": pty.close(), "ts": time.time()})
        time.sleep(2)


if __name__ == "__main__":
    main()
