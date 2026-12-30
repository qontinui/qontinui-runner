#!/usr/bin/env python3
"""
Mobile Feedback Loop for Qontinui Mobile Development

Captures screenshots and logs from Android device/emulator for AI analysis.
Similar to qontinui-runner's feedback loop but for mobile development.

Usage:
    python mobile-feedback.py screenshot          # Capture screenshot
    python mobile-feedback.py logs                # Capture recent logs
    python mobile-feedback.py capture             # Capture both
    python mobile-feedback.py watch [N]           # Capture every N seconds (default 5)
    python mobile-feedback.py devices             # List connected devices
    python mobile-feedback.py start-emulator      # Start the default emulator
    python mobile-feedback.py clear-logs          # Clear the logcat buffer

`-s <serial>` names the device for any verb that drives one (screenshot, logs,
capture, watch, clear-logs); without it the one ready device is used.

Exit codes: 0 done; 1 an error (adb missing, wedged or failing, or an answer
with no device listing, or an adb that exists but cannot be run, or an emulator
that start-emulator could not bring up); 2 a usage
error (an unknown verb, a bare -s, a watch interval that is not a positive
integer, more than one ready device and no -s, or several ready transports
sharing the one serial asked for, with or without -s, which -s cannot tell
apart); 3 NO READY
DEVICE -- adb answered, but no device (or not the `-s` one) is in state
`device`; the line printed names what adb showed for each serial
(`unauthorized`, `offline`, `no permissions (udev)`, or nothing attached).

adb is resolved in this order: $QONTINUI_ADB, `adb` on PATH, then
`platform-tools/adb` (`adb.exe` on Windows) under $ANDROID_HOME,
$ANDROID_SDK_ROOT, %LOCALAPPDATA%\\Android\\Sdk, ~/AppData/Local/Android/Sdk (Windows with
LOCALAPPDATA unset), ~/Android/Sdk,
~/Library/Android/sdk (Android Studio's default on macOS) and
~/.local/android-build/sdk. `devices` and the error lines name the adb chosen.
The runner resolves adb for its `device:android` capability in the same order,
but does not search ~/Library/Android/sdk or ~/AppData/Local/Android/Sdk, so
where adb is only under one of those this script finds it and the runner does not. An SDK-root candidate counts only when THIS process
may execute it (os.access X_OK), so a non-executable `adb` under an earlier root
does not shadow a working one under a later root. That is stricter than the
runner's test, which accepts any execute bit (mode & 0o111): an adb another
user owns at mode 0744 is the runner's pick and is skipped here.
"""

from __future__ import annotations

import re
import shutil
import subprocess
import sys
import os
import time
import json
from datetime import datetime
from pathlib import Path

# Output directory for feedback: $MOBILE_FEEDBACK_DIR when set, else
# `.dev-logs/mobile` under the CURRENT directory. Never derived from this file's
# own location: the script also ships as a render inside a skill directory
# (`.claude/skills/command-scripts/_scripts/`), where a path counted up from
# `__file__` lands inside the skills tree instead of the project.
MOBILE_LOGS = Path(os.environ.get("MOBILE_FEEDBACK_DIR") or Path.cwd() / ".dev-logs" / "mobile").resolve()
MOBILE_SCREENSHOTS = MOBILE_LOGS / "screenshots"
MOBILE_LOGCAT = MOBILE_LOGS / "logcat"


def ensure_dir(path: Path) -> Path:
    """Create an output directory at the moment a capture writes into it.

    Never at import: `--help`, `devices` or a failed ADB lookup must not leave
    an empty `.dev-logs/mobile/` tree in whatever directory the script ran from.
    """
    path.mkdir(parents=True, exist_ok=True)
    return path


#: Exit code for "adb answered, and no device is ready to drive". Distinct from
#: 1 (an error) so a caller -- `/mobile-verify` -- can tell "this box has no
#: phone" from "the capture broke", and register a wait for a box that has one.
NO_READY_DEVICE_EXIT = 3

#: The adb state of a device that can be driven.
READY_STATE = "device"


def _sdk_roots() -> list[Path]:
    """The Android SDK roots searched after PATH, in order."""
    roots: list[Path] = []
    for var in ("ANDROID_HOME", "ANDROID_SDK_ROOT"):
        value = os.environ.get(var)
        if value:
            roots.append(Path(value))
    local_app_data = os.environ.get("LOCALAPPDATA")
    if local_app_data:
        roots.append(Path(local_app_data) / "Android" / "Sdk")
    home = Path.home()
    # Windows with LOCALAPPDATA unset (a service or a stripped environment).
    roots.append(home / "AppData" / "Local" / "Android" / "Sdk")
    roots.append(home / "Android" / "Sdk")
    roots.append(home / "Library" / "Android" / "sdk")
    roots.append(home / ".local" / "android-build" / "sdk")
    return roots


def _resolve_sdk_tool(name: str, subdir: str, override_env: str | None = None) -> str:
    """Resolve an SDK tool: the override, PATH, then `<root>/<subdir>/<name>`
    under each SDK root (`.exe` on Windows). Falls back to the bare name, so a
    missing tool fails at the call with a FileNotFoundError naming it."""
    if override_env:
        explicit = os.environ.get(override_env, "").strip()
        if explicit:
            return explicit
    on_path = shutil.which(name)
    if on_path:
        return on_path
    exe = f"{name}.exe" if os.name == "nt" else name
    for root in _sdk_roots():
        candidate = root / subdir / exe
        if _is_runnable_file(candidate):
            return str(candidate)
    return name


def _is_runnable_file(path: Path) -> bool:
    """A regular file this process may execute. Stricter than the runner's
    `is_runnable_file` (`src-tauri/src/mcp/adb_helper.rs`), which accepts any
    execute bit; see the module docstring. Windows has no execute bit, so there
    a regular file is enough."""
    if not path.is_file():
        return False
    return os.name == "nt" or os.access(path, os.X_OK)


def get_adb_path() -> str:
    """Find the adb executable ($QONTINUI_ADB, PATH, then the SDK roots)."""
    return _resolve_sdk_tool("adb", "platform-tools", override_env="QONTINUI_ADB")


def get_emulator_path() -> str:
    """Find the emulator executable (PATH, then the SDK roots)."""
    return _resolve_sdk_tool("emulator", "emulator")


ADB_PATH = get_adb_path()
EMULATOR_PATH = get_emulator_path()


# Wall-clock bounds on the child processes this script WAITS ON, named ONCE each
# so a timeout's message and the bound it exceeded cannot drift apart.
# Unbounded, none of these could TIME OUT -- they could only HANG. `adb` hangs
# routinely (a half-connected device, a server mid-restart, an emulator still
# booting), and an unbounded `adb` call in a feedback loop is a session that
# never returns and never says why.
ADB_TIMEOUT_S = 120
#: `emulator -list-avds` only reads the AVD directory, but the emulator binary
#: is heavy to start on a loaded box.
EMULATOR_LIST_TIMEOUT_S = 60


def run_adb(args: list[str], check: bool = True) -> subprocess.CompletedProcess:
    """Run an ADB command.

    A timeout is a MEASUREMENT FAILURE, not an empty result: returning an empty
    `CompletedProcess` here would flow into `get_devices()` as "no devices
    attached" and into `get_logs()` as "no log lines", both of which read as
    facts about the phone rather than about this box.
    """
    cmd = [ADB_PATH] + args
    try:
        return subprocess.run(
            cmd, capture_output=True, text=True, check=check,
            timeout=ADB_TIMEOUT_S,
        )
    except subprocess.TimeoutExpired:
        print(
            f"ERROR: `adb {' '.join(args)}` did not answer within its "
            f"{ADB_TIMEOUT_S}s bound. That is UNKNOWN, not an empty answer -- "
            "adb is most likely wedged. Try `adb kill-server` and re-run. "
            f"(adb: {ADB_PATH})"
        )
        sys.exit(1)
    except subprocess.CalledProcessError as exc:
        said = (exc.stderr or "").strip() or (exc.stdout or "").strip() or "it printed nothing"
        print(f"ERROR: `adb {' '.join(args)}` exited {exc.returncode}: {said} (adb: {ADB_PATH})")
        sys.exit(1)
    except FileNotFoundError:
        print(
            f"ERROR: ADB not found (tried {ADB_PATH}). Install the Android SDK "
            "platform-tools, or point $QONTINUI_ADB or $ANDROID_HOME at it."
        )
        sys.exit(1)
    except OSError as exc:
        print(
            f"ERROR: cannot run adb at {ADB_PATH}: {exc.strerror or exc}. "
            "Point $QONTINUI_ADB at the adb executable itself."
        )
        sys.exit(1)


#: The states adb prints for a transport, besides `no permissions`.
ADB_STATES = frozenset({
    "authorizing", "bootloader", "connecting", "detached", "device", "host",
    "offline", "recovery", "rescue", "sideload", "unauthorized", "unknown",
})


def _split_device_line(line: str) -> tuple[str, str, list[str]] | None:
    """`(serial, state, fields)` of one listing line, or None when it is too
    short to be one.

    A serial may contain spaces (a wireless-debugging name such as
    `adb-R58 (2)._adb-tls-connect._tcp`), so the state is found by matching
    adb's own state words, never by position. What follows a state is only
    `key:value` fields (or, after `no permissions`, free text), which tells the
    state from the same word inside a serial. A line holding no known state is
    read by position, so a state adb adds later is still reported. That reading
    is a guess, so it never answers `device`: a line nobody understood must not
    make a phone ready. It says `unknown` instead. `no device` is not the state
    `device` either.
    """
    parts = line.split()
    if len(parts) < 2:
        return None
    for i in range(1, len(parts)):
        rest = parts[i + 1:]
        if parts[i] == "no" and rest and rest[0].startswith("permissions"):
            state = "no permissions"
        elif parts[i] == READY_STATE and parts[i - 1] == "no":
            continue
        elif parts[i] in ADB_STATES and all(":" in field for field in rest):
            state = parts[i]
        else:
            continue
        # The serial as printed: everything before the state word.
        before = re.match(r"\s*" + r"\s+".join([r"\S+"] * i), line)
        return before.group(0).strip(), state, rest
    state = "unknown" if parts[1] == READY_STATE else parts[1]
    return parts[0], state, parts[2:]


def parse_adb_devices(stdout: str) -> list[dict] | None:
    """Parse `adb devices -l` output into one entry per serial, with its STATE.

    `_split_device_line` finds the state. Never match the substring "device"
    anywhere in a line: `-l` adds a `device:<name>` field, and a
    `no permissions` line carries a `device.html` URL, so a substring test
    reads a line's fields instead of its state and can count a phone that
    cannot be driven as ready.
    Lines before the `List of devices attached` header (the daemon's
    `* daemon started successfully *`) are ignored, and so is any output that
    has no header at all -- that returns None: adb did not answer with a
    listing, which is UNKNOWN, never "nothing attached".
    """
    lines = [line.rstrip("\r").rstrip() for line in stdout.splitlines()]
    try:
        start = next(i for i, line in enumerate(lines) if line.strip() == "List of devices attached")
    except StopIteration:
        return None
    devices = []
    for line in lines[start + 1:]:
        if not line.strip() or line.lstrip().startswith("*"):
            continue
        split = _split_device_line(line)
        if split is None:
            continue
        device_id, state, fields = split
        model = ""
        for part in fields:
            if part.startswith("model:"):
                model = part.split(":", 1)[1]
        devices.append({
            "id": device_id,
            "type": "emulator" if device_id.startswith("emulator") else "physical",
            "model": model,
            "state": state,
        })
    return devices


def list_adb_devices() -> list[dict]:
    """Every serial adb lists, in any state. Exits 1 when adb's answer carries
    no listing at all (UNKNOWN, not "nothing attached")."""
    result = run_adb(["devices", "-l"])
    devices = parse_adb_devices(result.stdout)
    if devices is None:
        print(
            "ERROR: `adb devices -l` answered without a device listing, so which "
            f"devices are attached is UNKNOWN: {result.stdout.strip()[:200]!r} (adb: {ADB_PATH})"
        )
        sys.exit(1)
    return devices


def get_devices() -> list[dict]:
    """The devices ready to drive (state `device`)."""
    return [d for d in list_adb_devices() if d["state"] == READY_STATE]


def describe_not_ready(devices: list[dict], device_id: str | None = None) -> str:
    """One line naming why no device (or not `device_id`) is ready. Pure."""
    if device_id is not None:
        match = [d for d in devices if d["id"] == device_id]
        if not match:
            return f"no ready device: adb does not list {device_id}"
        return f"no ready device: {device_id} is {_state_label(match[0]['state'])}"
    if not devices:
        return "no ready device: adb lists nothing attached"
    named = ", ".join(f"{d['id']} {_state_label(d['state'])}" for d in devices)
    return f"no ready device: {named}"


def _state_label(state: str) -> str:
    return "no permissions (udev)" if state == "no permissions" else state


def require_ready_device(device_id: str | None = None) -> str:
    """The serial to capture from. Exits NO_READY_DEVICE_EXIT, before any
    capture directory exists, when no device (or not `device_id`) is in state
    `device`.

    With no `device_id`, adb itself would pick among EVERY listed transport --
    unauthorized and offline ones included -- and fail "more than one device"
    mid-capture. So the one ready serial is returned and pinned with `-s`, and
    more than one ready device exits 2: asking for `-s`, or, when every ready
    transport reports the same serial, saying `-s` cannot tell them apart.
    """
    devices = list_adb_devices()
    ready = [d for d in devices if d["state"] == READY_STATE]
    if device_id is not None:
        ready = [d for d in ready if d["id"] == device_id]
    if not ready:
        print(f"{describe_not_ready(devices, device_id)} (adb: {ADB_PATH})")
        sys.exit(NO_READY_DEVICE_EXIT)
    if len(ready) > 1:
        serials = [d["id"] for d in ready]
        if len(set(serials)) == 1:
            print(
                f"ERROR: {len(ready)} ready transports share the serial {serials[0]}, so -s "
                "cannot tell them apart; disconnect all but one, or drive adb with "
                "`-t <transport_id>` (adb devices -l) yourself"
            )
        else:
            print(f"ERROR: more than one ready device ({', '.join(serials)}); name one with -s <serial>")
        sys.exit(2)
    return ready[0]["id"]


def capture_screenshot(device_id: str = None, suffix: str = "") -> Path:
    """Capture a screenshot from the device."""
    timestamp = datetime.now().strftime("%Y%m%d_%H%M%S")
    filename = f"screenshot_{timestamp}{suffix}.png"
    output_path = ensure_dir(MOBILE_SCREENSHOTS) / filename

    # Capture to device temp, then pull
    device_path = "/sdcard/qontinui_screenshot.png"

    adb_args = []
    if device_id:
        adb_args = ["-s", device_id]

    run_adb(adb_args + ["shell", "screencap", "-p", device_path])
    run_adb(adb_args + ["pull", device_path, str(output_path)])
    run_adb(adb_args + ["shell", "rm", device_path], check=False)

    print(f"Screenshot saved: {output_path}")

    # Also save as 'latest' for easy access
    latest_path = MOBILE_SCREENSHOTS / "latest.png"
    if latest_path.exists():
        latest_path.unlink()
    # A copy on every OS: `Path.link_to` was removed in Python 3.12, and a hard
    # link would be rewritten in place by the next pull anyway.
    shutil.copy(output_path, latest_path)

    return output_path


def capture_logs(device_id: str = None, lines: int = 500, filter_app: bool = True) -> Path:
    """Capture recent logcat output."""
    timestamp = datetime.now().strftime("%Y%m%d_%H%M%S")
    filename = f"logcat_{timestamp}.txt"
    output_path = ensure_dir(MOBILE_LOGCAT) / filename

    adb_args = []
    if device_id:
        adb_args = ["-s", device_id]

    # Get recent logs, optionally filtered to our app
    if filter_app:
        # Filter for Expo/React Native logs
        result = run_adb(adb_args + ["logcat", "-d", "-t", str(lines), "ReactNative:V", "ReactNativeJS:V", "Expo:V", "*:S"], check=False)
        if not result.stdout.strip():
            # Fallback to all logs if no React Native logs found
            result = run_adb(adb_args + ["logcat", "-d", "-t", str(lines)])
    else:
        result = run_adb(adb_args + ["logcat", "-d", "-t", str(lines)])

    output_path.write_text(result.stdout)
    print(f"Logs saved: {output_path}")

    # Also save as 'latest' for easy access
    latest_path = MOBILE_LOGCAT / "latest.txt"
    latest_path.write_text(result.stdout)

    return output_path


def capture_all(device_id: str = None) -> dict:
    """Capture screenshot and logs."""
    screenshot_path = capture_screenshot(device_id)
    logs_path = capture_logs(device_id)

    # Write a summary JSON for AI consumption
    summary = {
        "timestamp": datetime.now().isoformat(),
        "device_id": device_id or "default",
        "screenshot": str(screenshot_path),
        "logs": str(logs_path),
    }

    summary_path = ensure_dir(MOBILE_LOGS) / "latest_capture.json"
    summary_path.write_text(json.dumps(summary, indent=2))

    print(f"\nCapture complete. Summary: {summary_path}")
    return summary


def list_emulators() -> list[str] | None:
    """The AVDs (Android Virtual Devices) defined here, or None when the list
    could not be read -- UNKNOWN, after an ERROR line saying why. `[]` means it
    was read and is empty."""
    try:
        result = subprocess.run(
            [EMULATOR_PATH, "-list-avds"], capture_output=True, text=True,
            timeout=EMULATOR_LIST_TIMEOUT_S,
        )
        if result.returncode != 0:
            said = result.stderr.strip() or result.stdout.strip() or "it printed nothing"
            print(
                f"ERROR: `emulator -list-avds` exited {result.returncode}, so the AVD "
                f"list is UNKNOWN -- not empty: {said} (emulator: {EMULATOR_PATH})"
            )
            return None
        avds = [line.strip() for line in result.stdout.strip().split("\n") if line.strip()]
        return avds
    except subprocess.TimeoutExpired:
        # Never `[]`: `start_emulator` answers that with "Create one in Android
        # Studio", which is wrong advice about a list nobody read.
        print(
            f"ERROR: `emulator -list-avds` did not answer within its "
            f"{EMULATOR_LIST_TIMEOUT_S}s bound, so the AVD list is UNKNOWN -- "
            f"not empty. (emulator: {EMULATOR_PATH})"
        )
        return None
    except FileNotFoundError:
        print(
            f"ERROR: Emulator not found (tried {EMULATOR_PATH}). Install the "
            "Android SDK emulator, or point $ANDROID_HOME at the SDK."
        )
        return None
    except OSError as exc:
        print(f"ERROR: cannot run the emulator at {EMULATOR_PATH}: {exc.strerror or exc}.")
        return None


def start_emulator(avd_name: str = None) -> bool:
    """Start an Android emulator. True only once one has booted; every False
    has printed why."""
    avds = list_emulators()

    if avds is None:
        return False
    if not avds:
        print("No AVDs found. Create one in Android Studio: Tools > Device Manager")
        return False

    if avd_name is None:
        avd_name = avds[0]
        print(f"Starting default emulator: {avd_name}")
    elif avd_name not in avds:
        print(f"AVD '{avd_name}' not found. Available: {avds}")
        return False

    # Start emulator in background. DELIBERATELY UNBOUNDED: this child is meant
    # to outlive this script, and `Popen` takes no `timeout=` -- the bound would
    # have to be on a `.wait()` that must never happen here. The boot wait below
    # is the bound that actually applies, and it is a poll loop with its own
    # ceiling rather than a wait on this process.
    subprocess.Popen(
        [EMULATOR_PATH, "-avd", avd_name],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        creationflags=subprocess.CREATE_NEW_PROCESS_GROUP if os.name == 'nt' else 0
    )

    print(f"Emulator '{avd_name}' starting... (this takes a moment)")

    # Wait for device to be ready
    print("Waiting for device to boot...")
    for _ in range(60):
        time.sleep(2)
        devices = get_devices()
        emulators = [d for d in devices if d["type"] == "emulator"]
        if emulators:
            # Check if boot completed
            result = run_adb(["-s", emulators[0]["id"], "shell", "getprop", "sys.boot_completed"], check=False)
            if result.stdout.strip() == "1":
                print(f"Emulator ready: {emulators[0]['id']}")
                return True

    print("Timeout waiting for emulator to boot")
    return False


def watch_mode(device_id: str = None, interval: int = 5):
    """Watch for changes and capture periodically."""
    print(f"Watch mode started. Capturing every {interval} seconds. Press Ctrl+C to stop.")

    try:
        while True:
            capture_all(device_id)
            time.sleep(interval)
    except KeyboardInterrupt:
        print("\nWatch mode stopped.")


def clear_logs(device_id: str):
    """Clear the logcat buffer of the ready device `device_id`."""
    run_adb(["-s", device_id, "logcat", "-c"])
    print(f"Logcat buffer cleared on {device_id}.")


def main():
    if len(sys.argv) < 2 or sys.argv[1] in ("-h", "--help", "help"):
        print(__doc__)
        sys.exit(0)

    command = sys.argv[1]
    device_id = None

    # `-s <serial>` may sit anywhere after the command; take it out before the
    # positional arguments (watch's interval, start-emulator's AVD) are read.
    rest = sys.argv[2:]
    if "-s" in rest:
        idx = rest.index("-s")
        if idx + 1 >= len(rest):
            print("ERROR: -s needs a device serial")
            sys.exit(2)
        device_id = rest[idx + 1]
        del rest[idx:idx + 2]

    # Every argument is read before the device gate, so a usage error is
    # reported as one (exit 2) whatever the device state.
    interval = 5
    if command == "watch" and rest:
        try:
            interval = int(rest[0])
        except ValueError:
            interval = 0
        if interval < 1:
            print(f"ERROR: the watch interval must be a positive integer of seconds, got {rest[0]!r}")
            sys.exit(2)

    if command in ("screenshot", "logs", "capture", "watch", "clear-logs"):
        device_id = require_ready_device(device_id)

    if command == "devices":
        devices = list_adb_devices()
        print(f"adb: {ADB_PATH}")
        if devices:
            print("Connected devices:")
            for d in devices:
                print(f"  {d['id']} ({d['type']}) {d['model']} [{_state_label(d['state'])}]")
        else:
            print("No devices connected.")

        avds = list_emulators()
        if avds:
            print("\nAvailable emulators (AVDs):")
            for avd in avds:
                print(f"  {avd}")

    elif command == "screenshot":
        capture_screenshot(device_id)

    elif command == "logs":
        capture_logs(device_id)

    elif command == "capture":
        capture_all(device_id)

    elif command == "watch":
        watch_mode(device_id, interval)

    elif command == "start-emulator":
        avd_name = rest[0] if rest else None
        if not start_emulator(avd_name):
            sys.exit(1)

    elif command == "clear-logs":
        clear_logs(device_id)

    else:
        print(f"Unknown command: {command}")
        print(__doc__)
        sys.exit(2)


if __name__ == "__main__":
    main()
