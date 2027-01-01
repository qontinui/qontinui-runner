# Claude Code 2.1.358: what the shipped http-hook carrier delivers

Plan `2026-09-20-terminal-session-state-comes-from-events-not-screen-scraping`,
Phase 1. Probed 2026-12-27 on Windows 11 (`claude --version` =
`2.1.358 (Claude Code)`), `--model haiku`, outside any qontinui runner.

The `*.json` files beside this one are type skeletons, never values;
`runner-repo-tests/tests/claude_event_fixtures.rs` enforces that. **UNKNOWN always carries the
reason it could not be answered.** The 2.1.285 answers next door cover the
statusLine questions, which are closed: no statusLine is registered.

## Method

`resources/session-restore/probe/drive_http_probe.py <scenario>`, one run per
scenario. It renders the runner's own `claude_lifecycle_hooks.json` against a
recorder on a loopback port, passes it with `--settings`, and drives one
interactive `claude` in a pseudo-terminal it owns. The operator's existing
`CLAUDE_CONFIG_DIR` was used, not a temporary one, because a hook payload needs
a real signed-in turn; the probe wrote nothing into it. `make_fixtures.py`
turned the recording into the skeletons.

`claude` here is the runner's identity shim, which starts the real binary as its
child. That matters to (d).

## (a) Do http hooks from a `--settings` carrier fire?

**Yes.** With `allowedHttpHookUrls` and `onFailure: continue` exactly as shipped,
`UserPromptSubmit`, `PermissionRequest`, `Notification`, `PostToolUse`, `Stop`,
`StopFailure`, `SubagentStop` and `SessionEnd` all arrived, each with
`X-Qontinui-Terminal` filled from the environment.

`onFailure: continue` holds: with the carrier naming a port nothing listens on,
the turn, its permission dialog and its file write all completed.

UNKNOWN: `PreCompact`, `PostCompact` and `PreToolUse` (no compaction and no
`Bash` call was made).

## (b) Which of `PermissionRequest` and `Notification{permission_prompt}` fire?

| Case | `PermissionRequest` | `Notification: permission_prompt` |
|---|---|---|
| another hook answers `allow` | at once | **never** |
| no hook answers, dialog left open 9 s | at once | 6.0 s later |
| `permission_mode: auto` | never | never |

So a `PermissionRequest` is no evidence that a human is needed: it fires
identically when the runner answers the ask itself. `PostToolUse` follows the
answer in both cases.

UNKNOWN: whether the notification follows an `AskUserQuestion` dialog.

## (c) What does `StopFailure` carry?

The error is in the key **`error`** (a string; `model_not_found` observed), and
there is no `error_type`. `StopFailure` replaced `Stop`. It carries no reset
time, no limit type and no account.

UNKNOWN: the value for a usage-limit stop and for transient throttling. Neither
can be produced on demand.

## (d) Does the caller's pid resolve to the terminal's `claude`?

**Yes, to a descendant of the process that was spawned, not to that process.**
Every post came from an image named `claude.exe` whose parent chain reached the
spawned pid, because the shim starts the real binary as a child. A check that
requires the peer to BE the pane's child would refuse every event; one that
requires it to be a `claude` inside the pane's process tree admits them.

UNKNOWN on Linux: not re-probed there on this version.

## Also observed

- **A `SubagentStop` follows every `Stop` by about one second although no
  subagent was used.** It carries an `agent_id`. A consumer that read it as a
  turn edge would be wrong once per turn.
- `context_window` now appears in most payloads. It holds only
  `context_window_size`, not usage.
