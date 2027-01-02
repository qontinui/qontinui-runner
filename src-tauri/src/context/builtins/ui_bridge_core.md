## UI Bridge Control - Core API Reference

UI Bridge enables AI-driven control of applications through a unified HTTP API. This context covers the core API that works with ANY UI Bridge-enabled application.

### Connection Setup

```python
from ui_bridge import UIBridgeClient

# Default connection (127.0.0.1:9876)
client = UIBridgeClient()

# Custom connection
client = UIBridgeClient(
    base_url="http://127.0.0.1:9876",
    timeout=30.0,
    api_path="/ui-bridge"
)

# Common connection targets:
# - Local runner:        http://127.0.0.1:9876
# - Android device or emulator: http://localhost:8087, after
#   `adb forward tcp:8087 tcp:8087` on this host (on ui-bridge-native
#   >= 0.11.0, only if the app's server adapter passes the socket's
#   `remoteAddress`; qontinui-mobile's does from master 070ff4d, which
#   reaches phones with the first Play release after versionCode 98)
# - iOS simulator:       http://localhost:8087
# - A phone's LAN IP (http://<device-ip>:8087): from @qontinui/ui-bridge-native
#   0.11.0, an unsigned off-device caller reaches only GET /ui-bridge/health
#   (and POST /ui-bridge/pair with an armed code); control routes answer
#   401 PAIRING_REQUIRED or PAIRING_UNCONFIGURED. This client does not sign.
#   Go through the runner instead: POST /ui-bridge/devices/{id}/pair (over a
#   USB cable with {}, on Wi-Fi with {"code": "<6 digits from the app>"}), then
#   POST /ui-bridge/devices/{id}/connect; the runner signs every request.
# - Web app (dev):       http://localhost:3001 (check app's configured port)
```

### Element Discovery

```python
# Get all registered elements
elements = client.get_elements()
for elem in elements:
    print(f"{elem.id}: {elem.type} - {elem.label}")
    print(f"  Actions: {elem.actions}")
    print(f"  State: visible={elem.state.visible}, enabled={elem.state.enabled}")

# Get specific element
elem = client.get_element("submit-button")

# Find elements by criteria
found = client.find(
    types=["button", "input"],      # Filter by element type
    interactive_only=True,           # Only interactive elements
    include_hidden=False,            # Exclude hidden elements
    limit=20                         # Max results
)

# Get full UI snapshot
snapshot = client.get_snapshot()
```

### Element Actions

All actions support wait options: `wait_visible=True`, `wait_enabled=True`, `timeout=10.0`

```python
# Click actions
client.click("button-id")
client.double_click("button-id")
client.right_click("button-id")

# Input actions
client.type("input-id", "hello world")
client.type("input-id", "replace", clear=True)  # Clear first
client.clear("input-id")

# Focus actions
client.focus("input-id")
client.blur("input-id")

# Selection actions (dropdowns, checkboxes)
client.select("dropdown-id", "option-value")
client.select("dropdown-id", "Option Label", by_label=True)
client.check("checkbox-id")
client.uncheck("checkbox-id")
client.toggle("checkbox-id")

# Scroll actions
client.scroll("container-id", direction="down", amount=100)
client.scroll("container-id", to_element="target-element-id")

# Hover
client.hover("element-id")
```

### Component Actions

Components expose high-level operations that orchestrate multiple element interactions:

```python
# List all components
components = client.get_components()
for comp in components:
    print(f"{comp.id}: {comp.name}")
    for action in comp.actions:
        print(f"  - {action.id}: {action.label}")

# Execute component action
result = client.execute_component_action(
    component_id="login-form",
    action_id="submit",
    params={"email": "user@example.com", "password": "secret"}
)

# Fluent syntax
result = client.component("login-form").action("submit", {...})
```

### Element State

```python
# Get current state
state = client.get_element_state("element-id")
print(f"Visible: {state.visible}")
print(f"Enabled: {state.enabled}")
print(f"Focused: {state.focused}")
print(f"Value: {state.value}")
print(f"Text: {state.text}")
print(f"Bounds: {state.rect}")  # {x, y, width, height}

# Wait for state
client.click("element-id", wait_visible=True, wait_enabled=True, timeout=10.0)
```

### Health & Connection

```python
# Check if server is reachable
if client.is_connected():
    print("Connected!")

# Get server health
health = client.health()
print(f"Status: {health.status}")
```

### Error Handling

```python
from ui_bridge import (
    UIBridgeError,
    ElementNotFoundError,
    ActionFailedError,
)

try:
    client.click("non-existent")
except ElementNotFoundError as e:
    print(f"Element not found: {e}")
except ActionFailedError as e:
    print(f"Action failed: {e}")
except UIBridgeError as e:
    print(f"Bridge error: {e}, code: {e.code}")
```

### HTTP API Endpoints (Raw)

If not using the Python client:

| Method | Endpoint                                            | Description              |
| ------ | --------------------------------------------------- | ------------------------ |
| GET    | `/ui-bridge/control/elements`                       | List all elements        |
| GET    | `/ui-bridge/control/element/:id`                    | Get element details      |
| GET    | `/ui-bridge/control/element/:id/state`              | Get element state        |
| POST   | `/ui-bridge/control/element/:id/action`             | Execute action           |
| GET    | `/ui-bridge/control/components`                     | List all components      |
| POST   | `/ui-bridge/control/component/:id/action/:actionId` | Execute component action (the runner's own UI; a connected SDK app's route is under "Two surfaces" below) |
| POST   | `/ui-bridge/control/find`                           | Find elements            |
| POST   | `/ui-bridge/ai/find`                                | NL element lookup        |
| GET    | `/ui-bridge/control/snapshot`                       | Get UI snapshot          |
| GET    | `/health`                                           | Health check             |

`/ui-bridge/ai/find` request body: `{ query: string, minConfidence?: number, includeHidden?: bool, context?: object, confidenceThreshold?: number }`.

- `includeHidden` (bool, optional, **default true**): match elements regardless of visibility — preserves historical front-end behaviour (the registry contains hidden elements like the children of a collapsed panel). Pass `false` to opt into the visibility filter.

`/ui-bridge/control/find` and `/ui-bridge/control/discover` take the **same** filter set (the SDK's `FindRequest`; `DiscoveryRequest` is a deprecated alias of it), and the runner now forwards it whole on both routes. Beyond the common filters (`types`, `element_type`, `text`, `exact_text`, `role`, `label`, `selector`, `root`, `interactiveOnly`, `includeHidden`, `limit`) that means `testId`, `contentRole`, `includeContent`, `contentOnly`, `skipSettle`, `settleTimeout` and the media filters (`includeMedia`, `mediaOnly`, `mediaType`, `brokenOnly`, `missingAltOnly`, `srcPattern`, `oversizeThreshold`) reach the SDK on **either** route. Both `interactive_only`/`interactiveOnly` and `include_hidden`/`includeHidden` spellings are accepted.

`includeHidden` defaults to **true** on both routes: the runner seeds it beneath the caller's filters (the SDK executor itself treats an unset flag as false), so pass `false` to apply the visibility filter. An explicit `null` counts as unset on both routes; before the runner build containing that fix, `/control/find` forwarded the `null` and the SDK read it as false. Until the runner build containing that seed, `/control/discover` dropped every off-viewport and zero-rect element when the flag was unset, and its six-key payload never carried the extra filters listed above.

`discover`/`find` and `/control/snapshot` are **different projections**, so their counts are not expected to match. `discover` is a live DOM scan (interactive selectors, plus registry content elements when `interactiveOnly` is false or `includeContent`/`contentOnly` is set, plus registry media when `includeMedia`/`mediaOnly` is set; `contentOnly` drops the selector scan), and it also returns **unregistered** nodes that `executeAction` can still resolve. `snapshot` is every registered element, with no visibility filter. The two also compute `state.visible` with different predicates: `discover` keeps `opacity:0` and marks off-viewport elements not visible, while `snapshot` marks `opacity:0` not visible and adds an occlusion hit-test. For the widest `discover`, send `{"interactive_only": false, "include_hidden": true, "includeMedia": true}`.

### Two surfaces: the runner's own UI and a connected SDK app

Every `/ui-bridge/control/*` route above acts on **the runner's own UI** (the Qontinui window itself); the one exception is a component route whose `:id` is the `appId` of a live WebSocket app, which goes to that app. An app that connected to the runner as a UI Bridge SDK app is a different target with its own registry, reached through **`/ui-bridge/sdk/*`**: its components and elements are unknown to the runner's own UI, so a control route answers not-found for their ids. Pick the family on purpose.

- `POST /ui-bridge/sdk/component/:id/action/:actionId` — the connected app's component action. `?app_id=<id>` addresses one registered app instead of the active connection. With no app connected it answers `success: false`; it never falls back to the runner's own UI.
- `POST /ui-bridge/sdk/element/:id/action` — the connected app's element action. With no app connected it falls back to the runner's own UI.
- `GET /ui-bridge/sdk/snapshot` — the connected app's snapshot. With no app connected it answers from the runner's own UI, so the route alone does not tell you which one answered: read `data.source`, which is `"sdk_app"` when a connected app answered and `"runner_ui"` when the runner's own UI did. An answer with no `data.source` (a runner that predates the label, or an answer whose `data` is not an object) is UNKNOWN, not the app. `?app_id=` never falls back.
- `POST /ui-bridge/sdk/control/batch` — a batch run by the connected app: `action`, `componentAction`, `wait` and `snapshot` steps, in an `actions` array (alias: `steps`). It never falls back to the runner's own UI, and an app on a ui-bridge build that predates a step kind fails that step as invalid.

Only "no app connected" falls back (where a route falls back at all). A connected app that fails is reported as that failure (`failure_origin`, `code`) and the action is not retried on the runner's own UI.

### Choosing a wait / nav / batch primitive

Prefer these primitives over `sleep N && re-discover`; they all already exist. Each pairs a bounded wait or a single round-trip with a verification signal, which is usually what the naive sleep is trying to approximate.

**Waits** — use instead of fixed sleeps:

- `POST /ui-bridge/control/wait-for-element-state` — wait until a known element id becomes `visible` / `enabled` / `disabled` / `ariaDisabled` / `focused`. 100 ms polling. Body: `{ id, state, timeout_ms }`. Use when you already have a registered element id. `enabled` is the derived fold `!(disabled || ariaDisabled)`. Note the camelCase `ariaDisabled` — `aria_disabled` is rejected with `error_detail.code = "INVALID_STATE"`. **Which of the two disabled signals you can actually wait on depends on the bridge build the app is running:** on a build that emits them separately, `disabled` and `ariaDisabled` distinguish the native attribute from the ARIA one; on a build that emits only the `enabled` fold, `disabled` still works (derived from `enabled`) but `ariaDisabled` is unanswerable — the wait returns `{found:false, reason:"state-not-observable", requested_state:"ariaDisabled"}` rather than silently burning the timeout. Treat that `reason` as "ask a different question", not as "the element is not ARIA-disabled"; `disabled` is the portable choice when you just need "not interactable".
- `POST /ui-bridge/control/wait-for-route` — wait until the current route matches a glob (`**` supported). Body: `{ pattern, timeout_ms }`. Use after a navigation trigger when the route is the observable signal.
- `POST /ui-bridge/ai/wait-for-element-condition` — structured-selector wait: `{ condition: 'present'|'visible'|'clickable'|'text-matches', target: { id|title|aria_label|text|type }, timeout_ms }`. Use when you don't have a registered id yet. Returns 408 on timeout.

**Tab navigation** — pick the simplest that works:

- `POST /ui-bridge/control/activate-tab/{tab_id}` — fire-and-forget Tauri event; fastest path when you just need the tab switched and don't need a signal back.
- `POST /ui-bridge/control/page/set-tab` — body `{ tab }`. Dispatches a `CustomEvent("ui-bridge-set-tab", …)` and reads back page ids so you get a verification signal in the response. Works even when the SDK is unresponsive. `pageId` is the FIRST `[data-page-id]` in the document — always the outer page wrapper, never a sub-view. `activePageId` is the deepest VISIBLE `[data-page-id]` inside that page wrapper — the sub-view you actually landed on; hidden means unmounted or `display:none` (zero rect), and it equals `pageId` when the page publishes no nested id (Settings sub-tabs carry none). `pageIdChain` lists the page ids along its ancestor path, outer → inner, consecutive duplicates collapsed. Assert on `activePageId` when you need the sub-view.
- `window.__UI_BRIDGE__.stateMachine.navigateTo("page-<slug>")` via `POST /ui-bridge/control/page/evaluate` — switches to the tab `<slug>` names through the app's own navigation handler.
- Prefer the three above to clicking navigation buttons via `POST /ui-bridge/control/element/<id>/action`: only `nav:terminal` and `nav:settings` are always on screen, every other page is an item of the `nav:more` menu and exists only while that menu is open. A pop-out window bound to one terminal page has no navigation and ignores tab changes.

**`page.pathname` vs `page.route.pattern`:** on the runner, `page.pathname` reflects the webview's HTML-history path and stays at the initial value across tab switches — tab navigation is React-state-only, not `history.pushState`. Prefer `page.route.pattern` and `page.route.id` for "what tab is active?" checks; both are wired to the active `MainTabId` via `useRouteAwareness`.

**Batch** — use when a manual-test sequence would otherwise need 3+ round-trips:

- `POST /ui-bridge/control/batch-execute` — mixed `action` / `componentAction` / `wait` / `snapshot` steps, serial, on the runner's own UI. Body `{ "actions": [...] }` (alias: `steps`), with `stop_on_error` (aliases: `stopOnError`, `stopOnFailure`) default `true`. A body carrying **neither** array key is a `400 steps_missing` — an empty batch is legal but has to be asked for (`{"actions": []}`), because silently succeeding on a key mismatch is what let this endpoint probe green while broken.
- A `componentAction` step is `{ "type": "componentAction", "componentId": "<id>", "actionId": "<actionId>", "params"?: {...} }` (plus an optional string `label`, echoed on its result): the body of `POST /ui-bridge/control/component/:id/action/:actionId` with the two ids moved into the step. A flat key beside `params` rides into `params`, and an explicit `params` key wins. `requestId`, `timeoutMs` and `verifyEffect` are action parameters here, exactly as on that route: the runner's own webview reads only `params`. A step runs in the tab its batch was sent to, so a `tabId` or `targetTabId` key on the step itself, whatever its value (`null` included), is refused, not dropped. Keys inside `params` are not the step's: their top-level `tabId` and `targetTabId` are dropped, as the SDK server drops them, and `__callerUserId` is dropped wherever it sits. A step whose `componentId` or `actionId` is not a non-empty string, whose `params` is neither absent, `null` nor an object, or that carries a tab key of its own, fails as THAT step with code `UB-VALIDATION-ERROR` (the grammar is quoted in its `error`) and dispatches nothing. The step's result is `{ index, type, label?, success, durationMs, data, error?, code? }`, `data` being the action's own answer; under `stop_on_error` the batch stops at the first failed step. A connected SDK app runs the same step through `POST /ui-bridge/sdk/control/batch`.
- `POST /ui-bridge/control/batch` and `POST /ui-bridge/control/batch-actions` — pure action batches with timing and pre/post snapshot diff. `/control/batch` spells the same array `steps`.

**Tauri invoke proxy** — drop the `page/evaluate + window.__TAURI_INTERNALS__.invoke(...)` boilerplate:

- `GET /ui-bridge/commands` — lists every command the runner will proxy, with `args_schema` / `response_schema`.
- `POST /ui-bridge/invoke/{command_name}` — body `{ args }`. Calls an allowlisted Tauri command directly. If the command you need isn't allowlisted, add it to `UI_BRIDGE_COMMANDS` in `src-tauri/src/ui_bridge_invoke.rs` (threat-review gate: no filesystem paths, credentials, or PTY handles).

**Console errors** — targeted retrieval, not "dump everything":

- `GET /ui-bridge/control/console-errors?since=<epoch-ms-or-ISO>&limit=&group=true&groupBy=&level=` — `since` accepts both epoch-ms numeric and ISO-8601 strings. Use `group=true` for fingerprint-rolled buckets on long runs. `level=` accepts a comma-separated allow-list (`error`, `warn`, `unhandledrejection`, `info`, `log`, `debug`, or `all`/`*`) to drop info-level entries the SDK captures via `console.warn`. Default unset returns everything (back-compat).

**Side-effect detection on clicks** — read before re-discovering:

- `click` / `doubleClick` actions on non-input elements automatically run an `expectChange` DOM-diff detector. The action response includes `expectChange: { effectChanged: boolean, remounted: boolean, preElementCount, postElementCount, preSignature, postSignature, preGeneration, postGeneration, settleMs }`. Read that instead of immediately calling `/control/snapshot` again; it'll usually tell you whether the click produced the side effect you expected.
- **`remounted: true` means the subtree was DESTROYED and REBUILT** even though it looks identical (same elements, same text — element IDs are deliberately preserved across remounts by the SDK registry). Any state living in that subtree is gone: a wizard's current step, a form draft, scroll position. Do NOT read `effectChanged: false` as "the click did nothing" without checking `remounted` — a same-shape remount used to be completely invisible here, which is how a wizard that reset itself on every click read as an inert button for an entire investigation.

### Common Patterns

**Wait for element to appear:**

```python
import time

def wait_for_element(client, element_id, timeout=10.0):
    start = time.time()
    while time.time() - start < timeout:
        try:
            elem = client.get_element(element_id)
            if elem and elem.state.visible:
                return elem
        except ElementNotFoundError:
            pass
        time.sleep(0.5)
    raise TimeoutError(f"Element {element_id} not found after {timeout}s")
```

**Interact with dynamic lists:**

```python
# Find all items matching a pattern
elements = client.get_elements()
list_items = [e for e in elements if e.id.startswith("list-item-")]

# Click first matching item
for item in list_items:
    if "target-text" in item.state.text:
        client.click(item.id)
        break
```
