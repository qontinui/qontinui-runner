# UI Bridge — Inspect & Interact with Frontend UI

Use the UI Bridge SDK to inspect page state, interact with elements, and verify UI behavior. This is a direct inspection tool — use `/ufix` (where your deployment provides it) or `/fix` instead if you need to fix a bug.

## Target Applications

Three applications have the UI Bridge SDK installed:

| Application | Base URL | Description |
|-------------|----------|-------------|
| **Web frontend** (Next.js) | `https://qontinui.io/api/ui-bridge` | qontinui-web frontend, direct HTTP |
| **Runner UI** (Tauri) | `http://127.0.0.1:9876/ui-bridge` | Runner's React frontend, proxied via Tauri IPC |
| **Mobile app** (React Native) | `http://localhost:8087/ui-bridge` | qontinui-mobile, via `ui-bridge-native` SDK (port 8087) |

All expose the same endpoints — the only difference is the base URL and access method.

**Determine target from user input.** Default to **web frontend** if ambiguous.

```bash
# Set BASE based on target:
# Web frontend:
BASE="https://qontinui.io/api/ui-bridge"

# Runner UI:
BASE="http://127.0.0.1:9876/ui-bridge"

# Mobile app (requires adb port forwarding for emulator):
#   adb forward tcp:8087 tcp:8087
BASE="http://localhost:8087/ui-bridge"
```

### Mobile App Notes

The mobile app uses `ui-bridge-native` (`UIBridgeNativeProvider`) which runs an HTTP server on port 8087 inside the device/emulator.

- **Emulator**: Run `adb forward tcp:8087 tcp:8087` to forward the port to localhost
- **Physical device**: `adb forward tcp:8087 tcp:8087` over USB, the same as the emulator (measured on an emulator only; on a physical phone it is unmeasured, see below). The device's LAN IP takes a hand `curl` only on an app older than device pairing; on a newer one, pair and connect through the runner. Device pairing: once the app runs `@qontinui/ui-bridge-native` 0.11.0 or later (read `data.uiBridge.version` from `GET /ui-bridge/health`), its server refuses an unsigned off-device caller on every route except `GET /ui-bridge/health` and, with a code armed in the app, `POST /ui-bridge/pair`: control routes answer `401 PAIRING_REQUIRED`, or `PAIRING_UNCONFIGURED` on an app with no pairing store, unless the app sets `allowUnauthenticatedNetwork`. A hand `curl` cannot sign, so a phone's LAN IP then cannot drive the app; the runner can. Over Wi-Fi, go through it: `GET http://127.0.0.1:9876/ui-bridge/devices` for the phone's `{id}`, `POST /ui-bridge/devices/{id}/pair` with `{}` over a USB cable or `{"code": "<6 digits>"}` armed in the app's Settings (add `"replace": true` after a revoke in Settings; prefer the cable, because a Wi-Fi pairing is plain HTTP), then `POST /ui-bridge/devices/{id}/connect` (its response's `authPath` reads `device-signed`) and drive it through the runner's `/ui-bridge/sdk/*` routes. The runner's `ui_bridge_mobile` context has the full flow. qontinui-mobile master passes the socket peer and ships the Settings pairing section; Play release versionCode 98 most likely predates both (its recorded AAB mtime is 2026-11-14, not yet checked against Play; the SDK bump reached master 2026-12-05). `adb forward` is admitted as on-device only when the app's server adapter passes the socket's `remoteAddress` (measured on an Android 11 emulator; physical phones unmeasured). See ui-bridge `docs-site/docs/guides/mobile.md#device-pairing`.
- **Fallback**: If the native HTTP server is unavailable, use screenshot-based verification instead.
  `mobile-feedback.py` is carried by the `command-scripts` skill; it needs Python 3 and Android `adb`:
  ```bash
  command_script() {  # print the path of helper $CS_REL, carried by the command-scripts skill
    local d="$PWD" c
    while :; do
      c="$d/.claude/skills/command-scripts/_scripts/$CS_REL"
      [ -f "$c" ] && { printf '%s\n' "$c"; return 0; }
      [ "$d" = / ] && break; d=$(dirname "$d")
    done
    c="$HOME/.claude/skills/command-scripts/_scripts/$CS_REL"
    [ -f "$c" ] && { printf '%s\n' "$c"; return 0; }
    echo "command-scripts: _scripts/$CS_REL not found in .claude/skills/command-scripts/ under $PWD, any parent of it, or $HOME -- the command-scripts skill is not provisioned here" >&2
    return 1
  }
  MF=$(CS_REL=mobile-feedback.py command_script) && python3 "$MF" capture
  # It prints the path of each file it saved; read the screenshot it names.
  ```

## SDK vs Control Endpoints

UI Bridge exposes two endpoint families. Choose the right one based on what you're inspecting:

| Aspect | Control (`/ui-bridge/control/*`) | SDK (`/ui-bridge/sdk/*`) |
|--------|----------------------------------|--------------------------|
| **Inspects** | The runner's own Tauri/React UI | An external app connected via the UI Bridge SDK |
| **Use when** | Debugging runner UI bugs, verifying runner state | Debugging web/mobile frontend bugs in the connected app |
| **Availability** | Always available when the runner is running | Only available when an SDK app is connected |
| **Connection** | Built-in, no setup needed | Requires `POST /ui-bridge/sdk/connect` with the app URL |
| **Check status** | N/A | `GET /ui-bridge/sdk/status` |

**Decision rule:** If you are fixing a bug in the runner UI itself, use Control endpoints. If you are fixing a bug in qontinui-web, qontinui-mobile, or any other SDK-integrated app, use SDK endpoints.

## Response Formats

All UI Bridge endpoints return responses wrapped in an `APIResponse` envelope:

```json
{
  "success": true,
  "data": {},
  "timestamp": 1710000000000,
  "_meta": {}
}
```

### The _meta Field

The `_meta` object provides context about data freshness and relay behavior:

| Field | Type | Meaning |
|-------|------|---------|
| `stale` | `boolean` | `true` if the returned data is from cache and may not reflect current UI state |
| `staleSinceMs` | `number` | Milliseconds since the last successful live refresh (present when stale is true and a timeout/error occurred) |
| `fallback` | `boolean` | `true` if the response is a fallback due to relay failure |
| `reason` | `string` | Human-readable explanation of why a fallback was returned |

### Example Responses

**Success (live data):**
```json
{"success": true, "data": {"elements": []}, "timestamp": 1710000000000, "_meta": {"stale": false}}
```

**Stale (no SSE listeners, cached data returned):**
```json
{"success": true, "data": {"elements": []}, "timestamp": 1710000000000, "_meta": {"stale": true, "fallback": true, "reason": "..."}}
```

**Stale with timeout:**
```json
{"success": true, "data": {"elements": []}, "timestamp": 1710000000000, "_meta": {"stale": true, "staleSinceMs": 15000}}
```

**Fallback (a read with a default value; no tab answered):**
```json
{"success": false, "error": "SDK_DISCONNECTED: ...", "code": "UB-ACTION-FAILED", "suggestions": ["..."], "data": [], "timestamp": 1710000000000, "_meta": {"fallback": true, "reason": "..."}}
```
On an SDK release containing plan `2026-11-08-relayed-ui-bridge-actions-have-no-browser-case` Phase 5, a read with a default value (action history, recent effects, states, active states, state groups, transitions, the state snapshot, intents, annotations, element history, and specs on a server with no injected specs) answers `success: false` when no tab answered it; an older SDK answered `success: true` with the same `data` and `_meta`, so read the app's resolved SDK version before relying on either. `data` still carries the default (an empty list or object) and `_meta.fallback: true` marks it as the default, so an empty `data` there means "the page could not be asked", never "the page has none". **Branch on `_meta.fallback`, not on `code` or `error`:** the code is `UB-ACTION-FAILED` when no tab was connected or the command was dropped, and `UB-ACTION-TIMEOUT` when a tab was asked and no result came back; for those causes `error` carries the relay's own message. When the tab's SDK has no case for the action, `error` is the tab's own message (`Unknown command action: <action>`) and the code comes from what the tab posted: `UB-UNSUPPORTED-ACTION` from a current tab, `UB-UNKNOWN-ERROR` from an older one (it posts `UNKNOWN_COMMAND`, which has no mapping), and `UB-ACTION-FAILED` only when the tab posted no payload at all; `_meta.tabFailure` carries the tab's payload when it posted one. This shape is for those default-value reads only. The unpinned snapshot-cache reads (`/control/snapshot`, `find`, the element reads, without `?tabId=`) still answer `success: true` with `_meta.fallback: true` over cached data when no tab answers and the cache was filled, and fail when it never was; a read pinned with `?tabId=` never answers from the cache, so it fails whenever its tab does not answer.

**Error:**
```json
{"success": false, "error": "Element not found", "timestamp": 1710000000000}
```

## When the SDK Is Not Connected

If Control endpoints return `"Frontend did not become ready"` errors, the SDK hasn't loaded in the webview. This typically means the webview itself has a problem (connection refused, blank screen, crash).

**The `/control/snapshot` endpoint automatically falls back to a native window capture** when the SDK is not connected. Check for `"source": "native_capture"` in the response — it will include a `screenshot` field (base64 PNG) showing what the webview is actually displaying, plus a `reason` field explaining why the SDK path failed.

You can also use these endpoints directly — they work without the SDK:

```bash
# Native window capture — works even when SDK/React is completely dead (Runner only).
# A whole-window capture reads the runner window itself (captureBackend
# "Webview2CapturePreview" or "MonitorCrop"), so it needs no SDK.
# envelope-ok: a by-hand diagnostic; the reader takes data.sha256 off the printed answer into the cache fetch below
curl -s -X POST http://127.0.0.1:9876/ui-bridge/vision/capture -H "Content-Type: application/json" -d '{}'
# Returns: {"success":true,"data":{"sha256":"<64 hex>","width":...,"height":...,"format":"jpeg",...}}
# Fetch the image bytes by that sha256:
curl -s -o runner-window.jpg "http://127.0.0.1:9876/ui-bridge/vision/cache/<sha256>"

# Health endpoint includes diagnosticScreenshot when ready:false for >30s
curl -s http://127.0.0.1:9876/ui-bridge/health
# Check data.diagnosticScreenshot.screenshot if present
```

Open the captured image (or decode the health `diagnosticScreenshot` base64 PNG) to visually inspect the error. This is essential for diagnosing webview-level issues (ERR_CONNECTION_REFUSED, blank pages) that the SDK can never report.

## Quick primitive selector

Before reaching for `sleep N && re-discover` or `page/evaluate + __TAURI_INTERNALS__`, check whether one of these existing primitives fits. Full details in the `ui_bridge_core.md` builtin context under "Choosing a wait / nav / batch primitive".

- **Wait for an element** — `POST /control/wait-for-element-state` (registered id) or `POST /ai/wait-for-element-condition` (structured selector, no id yet).
- **Wait for a route** — `POST /control/wait-for-route` with a glob pattern (`**` supported).
- **Switch tabs** — `POST /control/activate-tab/{id}` (fire-and-forget), `POST /control/page/set-tab` (verification signal), or `stateMachine.navigateTo("page-<slug>")` via `page/evaluate` (state-machine side effects). Avoid `element/<id>/action` on sidebar buttons.
- **Batch a sequence** — `POST /control/batch-execute` for mixed action/wait/snapshot, `POST /control/batch` / `/control/batch-actions` for pure action batches.
- **Call a Tauri command** — `GET /ui-bridge/commands` to list, `POST /ui-bridge/invoke/{cmd}` to call. No `page/evaluate` boilerplate.
- **Recent console errors** — `GET /control/console-errors?since=<epoch-ms-or-ISO>&group=true` (both numeric and ISO-8601 `since` are accepted).
- **Did that click do anything?** — Read `expectChange` in the click/doubleClick response instead of re-snapshotting.
- **Can a user get from A to B, or where do they get stuck?** — Read the journey ledger instead of driving the path: `GET /apps/{app_id}/journey/{reachable,steps,dead-ends,prior-knowledge,frontier}` on the runner API root (not under `/ui-bridge`), or the `journey_*` tools in ui-bridge-mcp. How to read an answer, and whether your build has the routes: `knowledge-base/qontinui-specific/ui-bridge.md` → "Journey queries".

## API Quick Reference

### Inspection

```bash
# Full UI snapshot — elements, state, values (ALWAYS start here)
# Auto-falls back to native window screenshot if SDK is not connected
curl -s $BASE/control/snapshot

# Force element discovery (call if snapshot returns stale/empty data)
curl -s -X POST $BASE/control/discover -H "Content-Type: application/json" -d '{"interactive_only": false}'

# List all registered elements
curl -s $BASE/control/elements

# Get specific element details
curl -s $BASE/control/element/<element-id>

# Runner only: attributes of every descendant of a registered element,
# registered or not (title, role, aria-label, name, type, data-*, and class
# cut at 80 chars) -- the only read of an UNREGISTERED descendant's title
# attribute, such as an inner span's hover title. depth defaults to 3, clamped 1..6.
curl -s "$BASE/control/element/<element-id>/tree?depth=1"
```

`element/<id>` never carries a descendant's `title` attribute. `/tree` serializes only the attributes listed above, so any other attribute's absence from `attrs` is UNKNOWN, not absent, and so is a class token past the 80-character `class` cut. The node-cap and depth bounds, the redaction caveat and a worked example: `knowledge-base/qontinui-specific/ui-bridge.md` → "1. Control API".

### Interaction

All 17 SDK standard actions are supported. Common examples:

```bash
# Click / Double-click / Right-click
curl -s -X POST $BASE/control/element/<id>/action -H "Content-Type: application/json" -d '{"action": "click"}'
curl -s -X POST $BASE/control/element/<id>/action -H "Content-Type: application/json" -d '{"action": "doubleClick"}'
curl -s -X POST $BASE/control/element/<id>/action -H "Content-Type: application/json" -d '{"action": "rightClick"}'
# click on a <details> is retargeted to its first direct-child <summary> (a native click on <details> toggles
# nothing); a <details> with no <summary> is refused with an error naming the `toggle` action.

# Type text (with optional clear-first and keystroke delay)
curl -s -X POST $BASE/control/element/<id>/action -H "Content-Type: application/json" -d '{"action": "type", "params": {"text": "value", "clear": true}}'

# Clear / Focus / Blur
curl -s -X POST $BASE/control/element/<id>/action -H "Content-Type: application/json" -d '{"action": "clear"}'
curl -s -X POST $BASE/control/element/<id>/action -H "Content-Type: application/json" -d '{"action": "focus"}'
curl -s -X POST $BASE/control/element/<id>/action -H "Content-Type: application/json" -d '{"action": "blur"}'

# Hover: forces the real CSS :hover state (group-hover / hover: rules apply) and HOLDS it
# until unhover, the next hover/hoverClick, a dispatched write-class action, or the TTL
# (params.holdMs, default 30000, ceiling 300000).
curl -s -X POST $BASE/control/element/<id>/action -H "Content-Type: application/json" -d '{"action": "hover"}'
curl -s -X POST $BASE/control/element/<id>/action -H "Content-Type: application/json" -d '{"action": "hover", "params": {"holdMs": 5000}}'
# Unhover: releases the page's one forced hover, whichever element it names (a no-op success when none is held)
curl -s -X POST $BASE/control/element/<id>/action -H "Content-Type: application/json" -d '{"action": "unhover"}'

# Select dropdown option
curl -s -X POST $BASE/control/element/<id>/action -H "Content-Type: application/json" -d '{"action": "select", "params": {"value": "option1"}}'

# Scroll. scrollIntoView succeeds only when the element is visible afterwards (or already was:
# alreadyVisible:true, nothing is called); otherwise it FAILS with code NO_SCROLL_EFFECT
# (success:false), even if some ancestor moved but left the element hidden. Plain element
# scroll fails NO_SCROLL_EFFECT when the scroll position did not change (e.g. at a boundary).
# alreadyVisible:true means the element is inside the window AND inside the clip box of every
# clipping ancestor (overflow auto/scroll, or hidden/clip with overflowing content), not just the window.
curl -s -X POST $BASE/control/element/<id>/action -H "Content-Type: application/json" -d '{"action": "scroll", "params": {"direction": "down", "amount": 300}}'
curl -s -X POST $BASE/control/element/<id>/action -H "Content-Type: application/json" -d '{"action": "scrollIntoView"}'
# Page scroll of an inner container (content that lives in an overflow:auto pane, not the window):
# page/scroll takes an optional "selector" or "elementId" naming the container to scroll. A named
# container that is missing fails ELEMENT_NOT_FOUND; one that does not move fails NO_SCROLL_EFFECT.
# With neither, the page's own scroll container is used and an immovable page keeps changed:false.
curl -s -X POST $BASE/control/page/scroll -H "Content-Type: application/json" -d '{"top": 300, "selector": "[data-test=\"pane\"]"}'

# Check / Uncheck / Toggle
curl -s -X POST $BASE/control/element/<id>/action -H "Content-Type: application/json" -d '{"action": "check"}'
curl -s -X POST $BASE/control/element/<id>/action -H "Content-Type: application/json" -d '{"action": "uncheck"}'
curl -s -X POST $BASE/control/element/<id>/action -H "Content-Type: application/json" -d '{"action": "toggle"}'

# Drag element to target
curl -s -X POST $BASE/control/element/<id>/action -H "Content-Type: application/json" -d '{"action": "drag", "params": {"target": {"elementId": "target-id"}, "steps": 20}}'

# Submit / Reset form
curl -s -X POST $BASE/control/element/<id>/action -H "Content-Type: application/json" -d '{"action": "submit"}'
curl -s -X POST $BASE/control/element/<id>/action -H "Content-Type: application/json" -d '{"action": "reset"}'

# Send keyboard events (works with xterm.js terminals, canvas elements, etc.)
curl -s -X POST $BASE/control/element/<id>/action -H "Content-Type: application/json" -d '{"action": "sendKeys", "params": {"keys": [{"key": "a"}, {"key": "Enter"}, {"key": "v", "modifiers": {"ctrl": true}}]}}'
```

**Reading a hover.** `hover`, `hoverClick` and `unhover` (`@qontinui/ui-bridge`
0.38.0 and later) answer with a `forcedHover` report. `forcedHover.applied`
says what the hover forced. `revealed` lists the registered elements whose
`opacity`, `visibility`, `display` or `pointer-events` changed, before and
after, so it tells you which controls the hover uncovered. `settled` is `true`,
`false` (the settle timed out) or `"frame-only"`. When `unreadableSheets` is
above 0, or `complete` is `false`, some `:hover` rules could not be forced, so
the reveal is UNKNOWN-complete, not clean. `forcedHover.released` says what a
release did. Its `restore` is `verified` when every revealed element reads its
before-hover values again and no rewritten selector was changed. It is
`restored_with_drift` when one does not (see `drift`) or the app changed a
rewritten selector during the hold (see `selectorDrift`), and `nothing_held`
for an `unhover` with nothing to release. A held hover
lets a `click` on a revealed control pass the pointer-events check, and that
click then releases the hover. Read-only actions (`scroll`, `scrollIntoView`,
`focus`, `blur`) keep it held. App JavaScript that reads `el.matches(':hover')`
still sees `false`.

### JavaScript Evaluation

```bash
# Execute JavaScript in the webview (Runner only)
curl -s -X POST $BASE/control/page/evaluate -H "Content-Type: application/json" -d '{"expression": "document.title"}'
```

This is a powerful escape hatch for interacting with elements that the standard action system can't reach (e.g., canvas-based terminals, WebGL content). The expression is evaluated with `eval()` and the result is returned. Promises are automatically awaited.

### Terminal HTTP API (Runner only)

The Runner exposes a terminal management API at `http://127.0.0.1:9876` (separate from the UI Bridge endpoints).

```bash
# List terminal sessions
curl -s http://127.0.0.1:9876/terminals

# Create terminal
curl -s -X POST http://127.0.0.1:9876/terminals -H "Content-Type: application/json" -d '{"title": "My Terminal"}'

# Write to terminal (data is base64-encoded)
curl -s -X POST http://127.0.0.1:9876/terminals/{id}/write -H "Content-Type: application/json" -d '{"data": "base64..."}'

# Read terminal buffer
curl -s http://127.0.0.1:9876/terminals/{id}/buffer

# Resize terminal
curl -s -X POST http://127.0.0.1:9876/terminals/{id}/resize -H "Content-Type: application/json" -d '{"cols": 120, "rows": 40}'

# Close terminal
curl -s -X DELETE http://127.0.0.1:9876/terminals/{id}
```

### Navigation (web frontend only)

```bash
# Navigate to a route
curl -s -X POST $BASE/control/page/navigate -H "Content-Type: application/json" -d '{"url": "/build/workflows"}'

# Refresh page
curl -s -X POST $BASE/control/page/refresh

# Simulate clicking the window's X button (runner only; calls Tauri's native
# WebviewWindow::close(), which fires a proper CloseRequested event — the
# same path an OS X-click takes). `window.close()` via /control/page/evaluate
# is a no-op for top-level webviews, so drop to this for close-handler tests.
curl -s -X POST $BASE/control/page/close-request

# A RESTART that keeps PTY-holder panes alive (runner only): the teardown
# DETACHES every holder-backed terminal pane instead of killing it, so the next
# runner adopts it with its process still running. In-process panes still die.
# Without the field (or with any other value) the close kills every pane, as
# the X button does. Main window only: `handoff` with a non-main `label` is a
# 400; a runner with no main window (headless) answers 409 with context code
# HANDOFF_REQUIRES_MAIN_WINDOW — use force-close there, which takes the same
# field.
curl -s -X POST $BASE/control/page/close-request -H "Content-Type: application/json" -d '{"handoff": "holders"}'
curl -s -X POST $BASE/control/page/force-close -H "X-Qontinui-Force-Close: 1" -d '{"handoff": "holders", "reason": "restart"}'
```

### Console Errors

```bash
# Get recent console errors (default limit: 50)
curl -s $BASE/control/console-errors

# Get errors since a timestamp
curl -s "$BASE/control/console-errors?since=1707900000000"

# Get errors with custom limit
curl -s "$BASE/control/console-errors?limit=10"
```

Note: Console errors and HMR compilation errors are both included. HMR errors (TypeScript, module resolution, syntax errors from Next.js dev mode) are captured by intercepting EventSource connections to webpack/turbopack HMR endpoints.

### Browser Events Log

In development, the SDK captures browser events beyond just console errors — network failures, navigation, long tasks, resource errors, React crashes, WebSocket disconnections, and HMR compilation errors/warnings. All events are persisted to `.dev-logs/browser-events.jsonl` (JSONL, cleared on page load). Read this file for full browser-side debugging context.

### Components & Specs

```bash
# List registered components
curl -s $BASE/control/components

# Get component details
curl -s $BASE/control/component/<id>

# Execute component action
curl -s -X POST $BASE/control/component/<id>/action/<action_id> -H "Content-Type: application/json"

# List loaded specs
curl -s $BASE/control/specs
```

## Design Audit

The `runDesignAudit` command performs automated visual and accessibility checks on discovered UI elements. It uses WCAG 2.1 luminance-based contrast ratio calculations to detect readability issues.

**Endpoint:** `POST $BASE/design/audit`

```bash
# Run a runDesignAudit design audit on the current page
curl -s -X POST $BASE/design/audit -H "Content-Type: application/json" -d '{}'
```

**What runDesignAudit checks:**
- **Contrast ratios** � WCAG 2.1 luminance-based calculation: `(L1 + 0.05) / (L2 + 0.05)`
- **Select option visibility** � detects dark-background selects missing `color-scheme: dark`
- **Touch target sizes** � buttons and links smaller than 44x44px (also checkboxes, radios and switches when the answer carries `heuristicCoverage`)
- **Font sizes** � text smaller than 12px

**Three severity levels for contrast checks:**
| Severity | Contrast Ratio | Meaning |
|----------|---------------|---------|
| `error` | < 1.15:1 | Text is nearly invisible � foreground and background colors are almost identical |
| `warning` | < 3.0:1 | Fails WCAG AA for large text (18px+) � low contrast |
| `info` | < 4.5:1 | Fails WCAG AA for normal text (<18px) � insufficient contrast |

**Response format:**
Each heuristic finding includes an `element` ID, `issue` description and `severity`, and most carry a `fix` field with actionable instructions for resolving the problem.

**Read `mode` before reading the findings.** A current bridge answers with one of two report shapes (a runner or SDK server may wrap it under `data`):
- `mode: "heuristic"` (no style guide in the request and none loaded): the checks above, listed in `issues`. `heuristicCoverage` has one row per check; a non-zero `notMeasured` means elements that check could not judge, so an empty `issues` is not a clean result for them.
- `mode: "style-guide"` (a guide in the request body, else a loaded one): a style-guide audit, listed in `results`. It has no `issues` field, so do not read a missing `issues` as clean. Check `outcome`; `unknown` is not a pass.

In either mode, an answer with `truncated: true` did not check every element (so a `passed` `outcome` does not clear the page), and one with `resultsTruncated: true` lists only some findings, cut in element order rather than by severity. To widen it, send a higher `limit` (for `truncated`; default 2000) or `maxResults` (for `resultsTruncated`; default 1000) in the request body.

An answer with no `mode` is from an older bridge and can be either audit: read whichever of `results` or `issues` it carries.

A heuristic answer from a current web bridge (abridged):

```json
{
  "mode": "heuristic",
  "reason": "No style guide was provided in the request or loaded with loadStyleGuide",
  "issues": [
    {
      "element": "btn-submit",
      "issue": "Low contrast: 1.77:1 (rgb(150,150,150) on rgb(200,200,200)) — fails WCAG AA (4.5:1)",
      "severity": "warning",
      "fix": "Increase contrast to at least 4.5:1 for WCAG AA compliance"
    }
  ],
  "heuristicCoverage": [
    { "heuristic": "contrast", "status": "measured", "checked": 38, "notMeasured": 12 },
    { "heuristic": "select-dark-mode", "status": "measured", "checked": 2, "notMeasured": 0 },
    { "heuristic": "font-size", "status": "measured", "checked": 50, "notMeasured": 0 },
    { "heuristic": "touch-target", "status": "measured", "checked": 18, "notMeasured": 0 }
  ],
  "checkedElements": 50,
  "truncated": false,
  "resultsTruncated": false,
  "timestamp": 1710000000000
}
```

## Element Data Model

Each element in the snapshot contains:

| Field | Content |
|-------|---------|
| `id` | Element identifier (used in `/element/<id>/action`) |
| `element_type` | button, input, link, select, checkbox, etc. |
| `label` | Human-readable label |
| `actions` | Available actions, e.g. click, type, focus, clear, hover, unhover |
| `state.visible` | Whether element is visible |
| `state.enabled` | Whether element is enabled/interactive |
| `state.value` | Current input value |
| `state.text_content` | Displayed text |
| `state.checked` | Checkbox/radio state |
| `state.selected_options` | Selected dropdown options |
| `state.rect` | Position and size (x, y, width, height) |

## Modes

Interpret `$ARGUMENTS` to determine what to do:

### Snapshot Mode (default)
If the user provides no arguments, asks "what's on the page", or wants to see UI state:
1. Take a snapshot
2. Summarize the page: what page/view is active, key elements visible, notable state (form values, disabled buttons, error messages, loading states)
3. Present a structured summary — don't dump raw JSON

### Injected Mode (`--injected <url>`)
If the user passes `--injected <url>` (or asks to snapshot/interact a **bare pre-auth page** — sign-in / register / forgot-password — that ships no UI Bridge code), drive it via the `ui-bridge-inject` CLI in `@qontinui/ui-bridge-wrapper`. The CLI launches Chromium, injects the engine bundle into the bare page, and exposes it for snapshot/interaction. Below, `$WS` is your workspace root: the directory that contains the repo checkouts. The CLI is a **build artifact**: it exists only if `$WS/ui-bridge` is checked out AND its packages have been built (`npm run build` at the ui-bridge root); if either is missing, report injected mode as unavailable instead of improvising.

Pick a variant:

- **Variant A — quick one-shot snapshot (relay-free).** Best for "just show me what's on this bare page." Run each action with `--exec` (repeatable); the CLI runs them via the injected runtime and prints `{"action","result"}` JSON lines, then exits. No temp runner needed.

  ```bash
  node "${WS:?set WS to your workspace root, the directory holding your checkouts}/ui-bridge/packages/ui-bridge-wrapper/dist/inject-cli.cjs" \
    --url "<bare-page-url>" \
    --exec 'getControlSnapshot {}'
  # Prints {"action":"getControlSnapshot","result":{...elements...}} then exits.
  ```

- **Variant B — live drive (relay mode, default).** For multi-step interaction on a bare page — a temp runner's relay is not the deployed web relay, and a login-walled deployed page runs its multi-step pass in exec mode instead ("Authenticated Web Pages" below). Spawn a temp runner (your deployment's temp-runner spawner `$SPAWNER`, as `/manual-test` Phase 0 does — with no spawner there is no safe relay: registering a tab on your own primary runner changes its state, so use Variant A, or record the multi-step drive UNVERIFIED), then point `--relay` at the **temp runner's** `/ui-bridge` base — **NOT** the page origin (the injected bundle's `startRelayClient` POSTs there to register the tab):

  ```bash
  RELAY_BASE="http://127.0.0.1:${TEST_PORT}/ui-bridge"   # temp runner base, NOT the page origin
  node "${WS:?set WS to your workspace root, the directory holding your checkouts}/ui-bridge/packages/ui-bridge-wrapper/dist/inject-cli.cjs" \
    --url "<bare-page-url>" --relay "$RELAY_BASE" --ready-timeout 30000 &
  # Prints one stdout JSON line {"tabId":..,"uiBridgeRegistered":..,"url":..} then stays
  # alive until SIGTERM. Capture tabId (or poll the runner's /tabs) and drive the tab by
  # POSTing {"tabId":..,"action":..,"payload":..} to "$RELAY_BASE/relay/dispatch" (tabId may
  # be omitted when one tab is connected). The /control/* routes go over IPC to the temp
  # runner's own webview and never reach the tab. SIGTERM the CLI when done — it does not
  # exit on its own.
  ```

Then snapshot/interact with the same actions as Snapshot/Interact Mode, sent through `relay/dispatch` (the route-to-action mapping is in `/test-ui-bridge`'s injected-target section). The injected runtime waits for the DOM to **settle** (content painted + quiet, or a hard cap) before `ready()` returns, so on a client-rendered SPA (e.g. prod `qontinui.io/login`, a Next.js page) the first `snapshot`/`find` right after the CLI's ready line already sees the pre-auth controls — no manual poll needed. (Tune via `--settle-quiet`/`--settle-timeout`; `--no-settle` reverts to the old ready-only gate, which would need a poll.) If the target control mounts *lazily* after unrelated chrome paints, pass `--expect-selector '<css>'` so settle waits for that element specifically. If the controls still don't appear (`registration.totalRegistered: 0`, `elements: []`) or `ready()` throws `INJECTED_EXPECT_SELECTOR_UNMET` / `INJECTED_RUNTIME_NOT_SETTLED` (inject failed, slow hydration — raise `--settle-timeout`, or wrong selector), report **BLOCKED/UNVERIFIED**, not success. If you fill credentials into the page, **verify any authed result by observing the authed DOM on the page** (`snapshot`/`find`) — never infer success from a 2xx/redirect. Against a prod `--url` (`qontinui.io/login`), never complete a destructive register/signup, and confirm with the operator first.

### Authenticated Web Pages — autonomous (login-walled deployed routes)

**Use this when** you must verify a **logged-in** deployed page (e.g. `https://qontinui.io/digital-twin`, any `(app)` route) — NOT a bare pre-auth page. Two walls block the obvious paths and the symptoms look like a dead end, so reach straight for the harness below:
- A direct `curl` to `/api/v1/...` returns `401 {"error":"UNAUTHORIZED"}` (the web fastapi-users gate).
- The relay (`GET /api/ui-bridge/sdk/status`, `…/control/snapshot`) returns `401 {"code":"UNAUTHENTICATED","message":"UI Bridge relay requires a valid session token"}` — prod runs with `UI_BRIDGE_REQUIRE_AUTH=1`. **A relay 401 is NOT "SDK not connected" — it's "no bearer."** Don't conclude verification is impossible; authenticate.

**Path A — Cognito login harness (the default, fully autonomous).** The **`ui-bridge-login-web`** package bin (`@qontinui/ui-bridge-wrapper` ≥ 0.4.0 for the bin to *exist*; ui-bridge PR #86 — but see the **version floor** note under "Multi-step verification" below before you replay a `--storage-state-out` artifact, which needs a strictly higher floor on two packages) drives the entire OAuth redirect chain (app `/login` → Cognito hosted UI → `/auth/callback` → authed landing) in one headless Chromium tab via the injected transport, then confirms on the authed DOM. It is a **published bin** — it resolves the engine bundle from its own module tree, so it runs from ANY directory (no more "cd to the ui-bridge repo root"; the old untracked `scripts/login-web.cjs` was never committed and is gone). Origin plan: the `2026-06-05-ui-bridge-authed-web-drive-harness` plan.

```bash
export MSYS_NO_PATHCONV=1        # REQUIRED: Git Bash mangles leading-/ SSM names → ParameterNotFound
# One-time-per-machine: `npx playwright install chromium` (shared cache, persists).
# `npx -p` pulls the wrapper PLUS its browser peers — a bare `npx <pkg>` does NOT
# install peer deps, so the bin would fail to launch Chromium without the -p list.
LOGIN_WEB="npx -y -p @qontinui/ui-bridge-wrapper -p @qontinui/ui-bridge -p @qontinui/ui-bridge-headless -p playwright ui-bridge-login-web"
export UIB_LOGIN_EMAIL=$(aws ssm get-parameter --region eu-central-1 --name /qontinui/operator/email    --with-decryption --query Parameter.Value --output text)
export UIB_LOGIN_PASSWORD=$(aws ssm get-parameter --region eu-central-1 --name /qontinui/operator/password --with-decryption --query Parameter.Value --output text)
$LOGIN_WEB \
  --url "https://qontinui.io/login?next=%2Fdigital-twin" --success /digital-twin \
  [--expect-text "Delivery"] [--screenshot out.png] [--keep-open] [--headed]
# Prints ONE JSON line {ok, finalUrl, landingPath, uiBridgeRoute, errorText, ...}. Exit 0 = login confirmed.
```

Prefer a `?next=<urlencoded-path>` `--url` so the authed landing is **deterministic** and `--success` can assert the exact page (the app honors `next`; without it you land on the console's current default, which has moved more than once). `--success` matches the landing **pathname only** (never the query/fragment). Useful flags built into the bin (no need to fork it): `--expect-text "<comma-list>"` (assert every token is in the authed body — a real CI gate), `--screenshot <path>` (+ `--scroll-to <text>`), `--post-login-click "<css>"` (dismisses the co-pilot consent modal: `[data-testid='co-pilot-consent-not-now']` by default and for any artifact that will be REPLAYED. Use `[data-testid='co-pilot-consent-allow']` only in two cases. The first is a run that measures the page's own relay listener; it is the one legitimate `allow` replay, and it reads the operator's co-pilot preference first and restores it after. The second is a `--keep-open` parked tab you will drive through the relay. That tab is the operator's while it lives, so keep it short-lived and pin every call with `?tabId=`. See "Multi-step verification" below), `--keep-open` (park the authed session to drive from another process).

- **Credentials — pull from SSM, NOT the OS env vars (the #1 gotcha).** The `QONTINUI_TEST_*` **environment** variables are frequently **stale** — a stale env password fails login while the email "looks right" (this burned an entire session: both env cred sets were rejected by prod Cognito; the SSM password for the *same* `josh@qontinui.io` worked first try). The **authoritative** prod-operator creds live in **SSM** (`eu-central-1`): `/qontinui/operator/email` (= `josh@qontinui.io`) + `/qontinui/operator/password` (see the fetch in the block above; the harness reads `UIB_LOGIN_PASSWORD` / `UIB_LOGIN_EMAIL` / `--email`/`--password`). **`MSYS_NO_PATHCONV=1` is mandatory** for the `aws ssm` reads in Git Bash — without it the leading-`/` parameter name is path-converted to a Windows path and you get a misleading `ParameterNotFound`. **But that same `MSYS_NO_PATHCONV=1` also stops Git Bash converting a `--screenshot`/`--storage-state-out`/`--url`-adjacent *path* arg** — so a Git-Bash-style `--screenshot /d/your/workspace/_scratch/out.png` reaches Node unconverted and Windows resolves the leading `/` relative to the current drive root, silently writing to `D:\d\your\workspace\...` (the JSON `screenshotPath` still echoes the path you gave, so it *looks* fine — proven 2026-06-17). Fix: pass a **Windows-style path** for file-output flags (e.g. `--screenshot 'D:\your\workspace\_scratch\out.png'`), or scope `MSYS_NO_PATHCONV=1` to only the `aws ssm` subcommands (e.g. `MSYS_NO_PATHCONV=1 aws ssm …` per-call) so the login bin's path args still convert normally. Other SSM identities: `/qontinui/spec-ci/auth-email` (`ci-bot@qontinui.io`, what Spec CI logs in with) and `/qontinui/sso-verify/*` (a dedicated SSO-verify pool, own `verify-client-id`). Prefer `operator/*` for a verdict that needs the operator's own tenant data (e.g. plan citations); `spec-ci/*` for a generic authed crawl. Don't use `QONTINUI_TEST_LOGIN_*` (a *different*, often-hotmail identity).
- **The "looks like a login failure" but isn't trap.** Without `?next=`, the post-login landing is the console's current default. That is NOT `/dashboard`, it has moved more than once, and old console paths redirect (`/admin/coord/fleet` now permanently redirects to `/admin/coord/pipeline`). So a `--success`/`waitForURL` that guesses the landing reads a *successful* login as a **false timeout**. Pass `?next=<path>` in `--url` and the same `<path>` to `--success`, or match broadly ("any authed URL that is not Cognito and not the app `/login`"). A *real* bad-cred failure is distinguishable: the Cognito page shows `"Incorrect username or password."` (scrape it) — an **operator-resource blocker** (ask for valid creds; do **not** retry-loop → lockout). Also expect a per-session UI Bridge **consent modal** on the first authed load — dismiss it before driving, since it can overlay the page (`not-now` for anything you will replay; see `--post-login-click` above). (Proven 2026-06-16: this exact flow live-verified the Digital Twin "Delivery" card end-to-end.)
- **Multi-step verification (navigate + click + type + assert) — prefer the reusable auth artifact, don't fork the bin.** For a single page the built-in flags above usually suffice (`--url ?next=`, `--expect-text`, `--screenshot`, `--post-login-click`). For arbitrary multi-step driving, capture an auth artifact ONCE, **dismissing the consent modal with `not-now`**, and replay it through `ui-bridge-inject` (which has the full snapshot/find/click/`--exec` surface) WITHOUT re-driving the hosted-UI login each run. An artifact captured after `allow` replays the consent as granted, so the page's own relay listener mounts under the operator's bearer inside YOUR browser and spends the operator's relay budget — read the consent value before replaying (below). The pass itself is ONE exec-mode `--exec-stdin` run (the sequence after the version floor below), which executes every action in-page and makes **no relay request**:
  ```bash
  unset AUTH R; D="$(mktemp -d)" && AUTH="$D/auth.json" && R="$(mktemp -d)"   # two private 0700 directories: the artifact (the operator's session) and the pass's raw output (the operator's name and email)
  command -v cygpath >/dev/null 2>&1 && AUTH="$(cygpath -m "$AUTH")"   # Git Bash: node and jq open it themselves, so hand them a native path
  printf 'AUTH=%q R=%q\n' "$AUTH" "$R"   # a fresh shell loses both (and $INJECT): paste (or `eval`) this line before each later command
  # 1) Drive login once, write a reusable artifact (cookies + localStorage + multi-origin sessionStorage,
  #    incl. qontinui-web's sessionStorage bearer auth_bearer_access_token):
  $LOGIN_WEB --url "https://qontinui.io/login?next=%2Fdigital-twin" \
    --success /digital-twin --storage-state-out "$AUTH" \
    --post-login-click "[data-testid='co-pilot-consent-not-now']"
  chmod 600 "$AUTH"   # login-web writes it 0666 minus the umask; the 0700 directory already keeps other users out, and this keeps the file private if it is ever moved
  jq -r '.__sessionStorage["https://qontinui.io"] | if . == null then "NO ORIGIN MAP" else (.qontinui_copilot_session_consent // "absent") end' "$AUTH"  # revoked, or absent (no modal rendered); granted = capture again; NO ORIGIN MAP = wrong origin or a failed capture
  # 2) Drive any login-walled page with it, many times:
  INJECT="npx -y -p @qontinui/ui-bridge-wrapper -p @qontinui/ui-bridge -p @qontinui/ui-bridge-headless -p playwright ui-bridge-inject"
  $INJECT --url https://qontinui.io/digital-twin --storage-state "$AUTH" --exec 'getControlSnapshot {}'
  ```
  To read or act on ONE element in an `--exec` run: `executeElementAction {"id":"<id>","request":{"action":"<action>"}}` is the canonical action shape on every released runtime, and `getElementState {"id":"<id>"}` reads one element's state (enabled, visible, focused, ariaPressed, …). `@qontinui/ui-bridge` ≥ **0.47.0** (the release from plan `2026-11-08-ui-bridge-inject-exec-mode-is-a-second-class-driver`; 0.46.0 does not carry it) adds `getElement {"id":"<id>"}` (identity, state, box and actions — one `getControlSnapshot` element) and a typed `INVALID_REQUEST` naming the canonical shape for a mis-shaped action payload; an older injected runtime (below 0.47.0) answers `getElement` with `Unknown command action`, and does not check the action payload's shape: a missing or flat `request` throws a `TypeError`, an `elementId` spelling returns `ELEMENT_NOT_FOUND` ("Element undefined not found"), and a field beside `request` is silently dropped (a `type` then succeeds having typed nothing). Send only the canonical shape there.
  > **⚠️ VERSION FLOOR — replay needs a higher floor than capture, on TWO packages.** A storage state historically carried `__uiBridge_tabId` in sessionStorage, so replaying it re-registered the injected tab under the **operator's live tab id**. Floor **both** `@qontinui/ui-bridge-wrapper` ≥ **0.7.0** (the capture-side strip; the first *released* carrier — 0.6.1 was never published) **and** `@qontinui/ui-bridge-headless` ≥ **0.4.0** (the restore-side scrub, which is where the defense for artifacts *already captured* lives). The wrapper's peer range on headless was `>=0.3.0 <1` when this floor was set (wrapper 0.7.x), so it did **not** force 0.4.0. Read the range of the wrapper you actually resolve (`npm view @qontinui/ui-bridge-wrapper@<the version npx resolved> peerDependencies`) rather than from here. `npx` prints no version, so read `version` from the wrapper's `package.json` in the npx cache directory it ran from. The same `npx -y -p …` list followed by `node -p process.env.PATH` prints that directory's `node_modules/.bin` first. The `npx -p` line above names headless as its own top-level package with no version, so it resolves headless `latest`, which is above the floor — a version pin, a lockfile or a warm npx cache is what can hold it at 0.3.0, which replays `--storage-state` without scrubbing. Below either floor, pass an explicit `--tab-id` or strip the key from the JSON by hand. Full derivation: `knowledge-base/qontinui-specific/ui-bridge.md` → "Tab-identity safety on storage-state replay".
  Only when neither flags nor the artifact fit should you write a small custom driver against the injected transport's `ctx.page` (Playwright) — model it on `src/login-web-cli.ts`'s `drive` step.

  **A multi-step pass is ONE `--exec-stdin` run over that artifact** — navigate, wait, read, type, wait, read, click, wait, read. Exec mode makes no relay request, so it neither spends nor starves anyone's relay budget, and it needs no registered tab. The page's own API calls still run on the operator's session, so they count against whatever limits the backend applies to that session. `--exec-stdin` reads stdin to EOF before it runs anything, so compose the whole pass up front. After each action put a CLI-side `waitForSelector` on an element that proves the RESULT arrived and could NOT match before the action, such as the empty state after a no-match query, or the rows after an empty state. Never wait on the control you acted on: a selector that already matches returns at once and proves nothing. Where no such selector exists (a filter that may answer with the same rows), `sleep`, then read `getNetworkRequests {"urlPattern":…}` to show the action's own request completed, and record that step's settle time as UNKNOWN. `urlPattern` is a regular expression, so give it a plain substring of the request URL (one query parameter, say), never the URL with its `?`. An adaptive pass is several runs on the same artifact. Put `getNetworkRequests` FIRST, because the first call installs its fetch interceptor, and LAST with a high `limit`. The page's own fetches in that last list are the positive control. An `/api/ui-bridge` URL in it means the pass touched the relay, and a 429 on any URL is a failure to report. Take a `getControlSnapshot` once the data has arrived and another at the end, and compare them: everything you changed (a search, a filter) must read back at its starting value. For the substitute, put the same `getNetworkRequests` read just BEFORE the action as a baseline and require its `total` to grow, because an earlier request can match the same substring. Choose selectors with a discovery run first: `--exec-stdin` with a `waitForSelector` for the data, then `getControlSnapshot`. A result element that is absent before its action (an empty state) is not in that registry, so take it from a discovery run that performs the action once, or from the page source. The registry can lag the DOM: a snapshot taken right after a `waitForSelector` matched may not list the element yet, so take it from a later snapshot or from the page source. A first discovery run that knows no data selector yet can `sleep` a few seconds before its `getControlSnapshot` instead. A control the registry names only structurally (an xpath, or a selector ending in `:nth-child`) needs a stable attribute: the entry's own `state.dataset` may carry one (a `navId`, say), and otherwise the page source does, such as a `data-nav-id` on a navigation entry. An empty state that appears only because the data happens to be empty (a status filter with nothing in that status) does not prove the action's result: use the `sleep` + `getNetworkRequests` substitute for that step. Save these lines as `pass.ndjson`, one action per line, with the placeholders replaced:
  ```text
  {"action":"getNetworkRequests","payload":{}}
  {"action":"clickBySelector","payload":{"selector":"<the app's own nav entry for the target page>"}}
  {"action":"waitForSelector","payload":{"selector":"<an element that exists only once the target's data arrived>","timeoutMs":20000}}
  {"action":"getBrowserEvents","payload":{"type":"network","limit":250}}
  {"action":"getBrowserEvents","payload":{"type":"resource-error","limit":250}}
  {"action":"getControlSnapshot","payload":{}}
  {"action":"readValue","payload":{"selector":"<a summary element>"}}
  {"action":"readValue","payload":{"selector":"<the search input>"}}
  {"action":"typeInto","payload":{"selector":"<the search input>","text":"<a query that matches nothing>","clear":true}}
  {"action":"waitForSelector","payload":{"selector":"<the filtered result's empty state>","timeoutMs":10000}}
  {"action":"readValue","payload":{"selector":"<a summary element>"}}
  {"action":"typeInto","payload":{"selector":"<the search input>","text":"<its starting value, from discovery; usually empty>","clear":true}}
  {"action":"waitForSelector","payload":{"selector":"<an element that exists only once the target's data arrived>","timeoutMs":10000}}
  {"action":"getNetworkRequests","payload":{"urlPattern":"<a plain substring of the request that filter issues, e.g. one query parameter>","limit":50}}
  {"action":"clickBySelector","payload":{"selector":"<a filter control>"}}
  {"action":"sleep","payload":{"ms":2500}}
  {"action":"getNetworkRequests","payload":{"urlPattern":"<the same substring>","limit":50}}
  {"action":"readValue","payload":{"selector":"<a summary element>"}}
  {"action":"clickBySelector","payload":{"selector":"<the filter's starting value>"}}
  {"action":"sleep","payload":{"ms":2500}}
  {"action":"readValue","payload":{"selector":"<a summary element>"}}
  {"action":"readValue","payload":{"selector":"<the search input>"}}
  {"action":"getControlSnapshot","payload":{}}
  {"action":"getBrowserEvents","payload":{"type":"network","limit":250}}
  {"action":"getBrowserEvents","payload":{"type":"resource-error","limit":250}}
  {"action":"getNetworkRequests","payload":{"limit":500}}
  ```
  ```bash
  INJECT="npx -y -p @qontinui/ui-bridge-wrapper -p @qontinui/ui-bridge -p @qontinui/ui-bridge-headless -p playwright ui-bridge-inject"
  $INJECT --url "https://qontinui.io/<a page whose nav reaches the target>" --storage-state "$AUTH" --exec-stdin < pass.ndjson > "$R/pass-$(date +%s).raw.ndjson"
  ```
  After the LAST run on this artifact (an adaptive pass is several runs), delete it and the raw output: the artifact holds the operator's session (access and refresh tokens, and cookies), the output the operator's name and email. Copy anything you need out of `$R` first, masked. The guard refuses any path not named `auth.json`, so a wrong `$AUTH` can delete at most a file named `auth.json` and its emptied directory:
  ```bash
  s=0
  [ "${AUTH##*/}" = auth.json ] && rm -f -- "$AUTH" && rmdir -- "$(dirname -- "$AUTH")" || { echo "teardown skipped or incomplete: AUTH=$AUTH" >&2; s=1; }
  [ -n "$R" ] && rm -f -- "$R"/*.raw.ndjson && rmdir -- "$R" || { echo "raw cleanup skipped or incomplete: R=$R" >&2; s=1; }
  [ "$s" = 0 ]
  ```
  The recipe keeps the artifact in a private directory: `mktemp -d` makes one 0700, which stays private even when `$TMPDIR` is a shared scratch root. Never write it straight into a checkout or a shared directory. `typeInto` appends to what the field holds unless the payload says `"clear":true`, so the template clears before typing. The whole sequence is written before it runs, so the restore types the starting value the discovery run read, and the pass's own `readValue` of the search input confirms that value. The first wait allows 20 s because it covers the first data load after a cold start. Every later wait is a settle measure and uses 10 s. The restore click's own request may be impossible to isolate by substring (an "all" URL is often a prefix of every filtered one), so its settle latency is UNKNOWN. The end snapshot, compared with the first one, is what shows the restore took. Every snapshot of an authed page carries the operator's initials, name and email in the user menu label. The pass writes its raw output into `$R`, a second private directory (the artifact's `rmdir` needs that one empty), and the teardown deletes it. Anywhere shared, save only copies with those three values replaced by placeholders.
  Read 429s twice: in the last list's `status`, and in `ui-bridge-inject`'s stderr (`status of 429`). Stderr names no URL, and the list holds only the last 500 `window.fetch` calls made after it was armed, and a fetch the page aborts is in it with `error` set and no `status`, so a read filtered on `status` drops it. So a stderr 429 with no 429 in the list came from a load the list cannot see: the start page's own load before the interceptor was armed, a non-fetch request, or a fetch pushed out by 500 later ones. The template's `getBrowserEvents` reads, right after the first data wait and again at the end, name most of those. The page's own browser capture is installed during its UI Bridge provider's first render, before the interceptor and before any component's mount effect. What escapes it: resources loaded before hydration, module-level code, render-time calls in components rendered ahead of the provider, non-fetch requests (XHR), and resources `resource-error` does not cover (it sees `IMG`, `SCRIPT` and `LINK` elements, not a font a stylesheet pulls in). `type: "network"` records a failed `fetch` with its address in `requestUrl` (its `url` is the page's own address) and a `status` on HTTP errors only. `type: "resource-error"` records a failed script, stylesheet or image load with its `resourceUrl`. Three limits: the capture skips `/api/ui-bridge/` URLs, so a relay failure never appears there and the `getNetworkRequests` list stays the only in-page witness for relay URLs; every event type shares one buffer of 250 entries that drops the oldest first, which is why the template reads early; and a `type` read returns the oldest 100 unless you pass `limit`. A stderr failure that neither read names is UNATTRIBUTED. Report it so, never as clean, and never as the relay budget unless the list shows an `/api/ui-bridge` URL or `/health` shows a tab of yours. A `getConsoleErrors` answer of `{errors:[]}` is no signal either way: it reads `console.*` calls, and the browser's own `Failed to load resource` messages never pass through them. A control whose registry entry carries no selected or pressed state (a status tab, say) is read back through what it filters: the summary line, the rows, the last request's URL. Say which one you used. The measured pass, the budget it avoids and how to read each signal are in `knowledge-base/qontinui-specific/ui-bridge.md` → "The deployed relay's budget belongs to a principal".

**Path B — relay drive, for a handful of calls (server-side, when an authed tab is registered to the relay).** `_auth.ts` accepts a **coord device-JWT** as `Authorization: Bearer <jwt>` (verified via `/api/v1/devices/me`) in addition to a Cognito operator bearer — so the relay's `/control/*` endpoints can be driven **server-side**, against a tab already registered to that device's paired operator. Use it for a handful of calls (a read of a tab someone else registered, one round-trip). A multi-step pass runs in exec mode above by default. Drive one through the relay only when exec mode cannot do the job, such as a tab another process registered or a drive across processes. The relay budgets requests per PRINCIPAL, in lanes. Your call draws on the `read` or `write` command lane of the bearer you send. A tab's own transport (its command stream, its heartbeats and the result it posts back) draws on the transport sub-lanes of the bearer the TAB sends, never on a command lane. So put every relay call on the **device credential** when one resolves: on it, relay driving is viable at the command lanes' pace. Every answer past auth carries `X-RateLimit-Lane`, `X-RateLimit-Limit`, `X-RateLimit-Remaining` and `X-RateLimit-Reset-After`. Pace by `Remaining`. `unknown` there means "the relay could not count" (it is failing open), never room: then stay under `X-RateLimit-Limit` per `X-RateLimit-Reset-After` window and within the handful. Branch a 429 on its body `code`. `RATE_LIMITED` is your command lane. `UPSTREAM_RATE_LIMITED` is the identity backend, refused before any lane. `TRANSPORT_RATE_LIMITED`, whose `lane` names the stream, heartbeat or result sub-lane, is answered to a TAB's own transport, never to your call. You see it only as a lost result, a stale tab, or (a refused stream) a tab missing from `connectedTabs`. It means the tabs' transport overflowed its envelope, not that your calls were too many. The Path-A artifact also captures an **operator bearer** (sessionStorage `auth_bearer_access_token`). Driving with it spends the operator's budget, so treat it as a disclosed, degraded mode capped at that handful of calls, and say so in your report. Write the line `Authorization: Bearer <bearer>` to a 0600 file and pass it as `curl -H @<file>`, so the token never appears on argv. An agent's own relay tab is an operator-owned tab while it lives, so pin every call with `?tabId=`. Standalone non-interactive minting of a fresh **device-JWT** from the runner's on-disk encrypted store (outside the runner process) is **not** built; the runner's own `device_jwt_refresher` mints them in-process. See the gap/assessment in the `2026-06-17-standalone-device-jwt-mint-assessment` plan. Why the credential matters, and what a refused result or heartbeat looks like: `knowledge-base/qontinui-specific/ui-bridge.md` → "The deployed relay's budget belongs to a principal".

**Always** verify by observing the authed DOM (`snapshot`/`find`/visible text), never by a 2xx/redirect.

### Verify Mode
If the user says "verify", "check", "assert", or describes expected state:
1. Take a snapshot
2. Compare actual state against expected
3. Report pass/fail for each expectation with specifics on mismatches

### Interact Mode
If the user asks to click, type, navigate, or perform actions:
1. Take a snapshot first to understand current state
2. Execute the requested interactions (discover → find element → act)
3. Wait briefly, re-snapshot to show the result
4. Report what changed

### Explore Mode
If the user says "explore" or wants a walkthrough of available UI:
1. Discover all elements
2. Group elements by type and region
3. Identify interactive elements and their current states
4. Suggest possible interactions

## Workflow Rules

- **ALWAYS snapshot first** before any interaction, to understand the current page
- **Call discover** if snapshot returns empty or stale data
- **Re-snapshot after interactions** to show the effect of actions
- **Summarize, don't dump** — present human-readable descriptions, not raw JSON. Include element IDs in parentheses so the user can reference them.
- **After navigation or clicks that change the view**, wait 2 seconds then re-discover and re-snapshot
- **If the app is not responding**, check if the service is running. Suggest the project's own start command for that service (for a runner that is not running, the user's own way of starting it — never restart a running one).
- **Report errors clearly** — if an endpoint returns an error, explain what it means and suggest a fix

### Probe before you name a cause

A snapshot that comes back empty, a `discover` that 404s, a bridge port that refuses the
connection — those are **observations**, and they go into the report exactly as measured.
*"the frontend isn't running"*, *"the UI Bridge isn't served"*, *"this runner build
predates the endpoint"* are **causes**, and none of them may be written — nor turned into
the restart suggestion the rule above offers — until you have asked a
**second, independent instance** of the same door.

For a runner target the second instance is a **temp runner from your deployment's
temp-runner spawner** (`$SPAWNER`, per `/manual-test`), never the primary on `:9876`,
which you may not restart (CLAUDE.md → "Runner lifecycle"). Spawn one with
`POST $SPAWNER/runners/spawn-test` and drive the `ui_bridge_url` it returns. With no
spawner there is no second runner instance: say UNKNOWN and name the probe you ran.

```bash
SPAWNER="${SPAWNER:-}"   # re-set in THIS block: your spawner's base URL (shell env does not persist between Bash calls)
: "${SPAWNER:?SPAWNER unset in this shell — re-set it if your deployment has a spawner; take the own-runner arm ONLY if your deployment has none}"
curl -fsS --max-time 20 "$SPAWNER/runners"             # every runner the spawner knows
curl -fsS --max-time 25 http://127.0.0.1:$PORT/health   # the temp runner's own build
```

For a `qontinui-web` target it is the deployed instance rather than localhost:
`curl -sS -o /dev/null -w '%{http_code}\n' https://qontinui.io/`. **This rung is
unconditional** — no coord, no MCP tool, no credential — and a `401` or a `403` still
proves the route is *served*, which is exactly the claim a local connection refusal was
about to be used to deny. A temp runner that serves the route the primary does not settles
the question against the running BINARY rather than the code, and that is a different
remedy entirely.

**Where coord is reachable, ask what is already known:** `coord_recent_findings` for the
`resource_keys` you are about to touch, or the `topic` when you know the subsystem before
you know the files. `coord.findings` is pull-by-relevance — nothing pushes a peer's
diagnosis at you. If the tool is masked or its transport is dead, read the twin: `GET
/coord/agent-findings?resource_keys=…&topic=…&limit=…`. ⚠️ The two filters are **OR'd,
not AND'd** (`f.resource_keys && $2 OR ($3 IS NOT NULL AND f.topic = $3)`, qontinui-coord
`crates/coord/src/findings.rs`), so passing both **widens** the read instead of narrowing
it.

**If the second instance cannot be reached either, that is UNKNOWN** — not confirmation of
the local mechanism. Say UNKNOWN and name both probes you ran. Measured 2026-09-01: a
session declared a door dead for ~5h45m on a single local probe while it was live, and the
correct, well-keyed finding had been sitting in `coord.findings` for six hours (plan
`2026-08-28-probe-first-belongs-in-the-diagnosing-commands`).

## Example Output Format

When reporting a snapshot:

```
## Current Page: Task Runs

**Active view:** Task run list showing 5 recent runs

### Key Elements
- **Navigation:** Dashboard (nav-dashboard), Task Runs (nav-task-runs, active), Workflows (nav-workflows)
- **Filters:** Status dropdown (filter-status, value: "all"), Date range (filter-date)
- **Task Run List:**
  - Run #42 — "Test login flow" — Completed (run-42-status: "completed")
  - Run #41 — "Check dashboard" — Failed (run-41-status: "failed")
- **Actions:** New Run button (btn-new-run, enabled), Export button (btn-export, disabled)

### Notable State
- Export button is disabled (no runs selected)
- Run #41 shows error indicator
```

## User Input

$ARGUMENTS
