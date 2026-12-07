## UI Bridge Control - qontinui-mobile

This context documents the UI Bridge elements available in the qontinui-mobile React Native app.

### Connection

```python
from ui_bridge import UIBridgeClient

# Android device or emulator, after `adb forward tcp:8087 tcp:8087` on this host
client = UIBridgeClient("http://localhost:8087")

# iOS simulator
client = UIBridgeClient("http://localhost:8087")

# Physical device by LAN IP: works directly only while the app runs an SDK older
# than @qontinui/ui-bridge-native 0.11.0 (Play release versionCode 98 and
# earlier). On a newer app, go through the runner (see "Device pairing" below).
client = UIBridgeClient("http://192.168.1.100:8087")
```

**Device pairing.** From `@qontinui/ui-bridge-native` 0.11.0 (check
`data.uiBridge.version` from `GET /ui-bridge/health`, which stays open on the
LAN), the on-device server refuses an unsigned off-device caller on every route
except `GET /ui-bridge/health` and, with a code armed in the app,
`POST /ui-bridge/pair`. Control routes answer `401 PAIRING_REQUIRED`, or
`PAIRING_UNCONFIGURED` on an app with no pairing store, unless the app sets
`allowUnauthenticatedNetwork`. A caller on the phone itself, which is what
`adb forward` delivers, needs no pairing. It is admitted as on-device only when
the app's server adapter passes the socket's `remoteAddress` (measured on an
Android 11 emulator; physical phones unmeasured).

**Which qontinui-mobile builds do this.** master carries the whole change: the
SDK at `^0.14.0`, the adapter passing the socket peer and the signed bytes
(070ff4d), the keystore-backed pairing store (01c3d7a) and the Settings section
that arms the 6-digit code, shows the peer that consumed it, and revokes
(837306d). Play release versionCode 98 most likely predates all of them: its
AAB's recorded mtime in `release/android-builds.json` is 2026-11-14 (not yet
checked against the bundle Play holds), and the SDK bump reached master on
2026-12-05. The commit that set `versionCode` to 98 came later only to match
Play. The gate reaches phones only with the next Play roll. Read `data.uiBridge.version` from health rather than assuming which
build a phone runs.

The Python client cannot sign. The runner does: it signs every request to a
phone it has paired with, with a token the phone issued it that never crosses
the network again. To drive a phone over Wi-Fi, go through the runner:

1. `GET /ui-bridge/devices` for the phone's row `{id}`.
2. `POST /ui-bridge/devices/{id}/pair`. Over a USB cable send `{}`; no code is
   needed, and the runner also fetches the token by itself whenever it forwards
   or connects to a phone over one. An `adb connect` over Wi-Fi is not a cable.
   On Wi-Fi, tap Pair in the app's Settings and send the 6-digit code it shows,
   as `{"code": "123456"}`, within about 2 minutes; a code-less pair off a cable
   is refused. Prefer the cable. A Wi-Fi pairing is plain HTTP, so anyone on that
   network can read the token in the phone's answer. They can also pose as the
   phone, pass the code on to it, and get the same token, so nothing tells you
   it happened. The runner never returns the token. A local emulator needs no pairing at all:
   it admits the runner as on the phone itself.
3. `POST /ui-bridge/devices/{id}/connect`; its response's `authPath` reads
   `device-signed`. Then drive the phone with the runner's `/ui-bridge/sdk/*`
   routes.

A connect to a phone that requires pairing the runner has not done fails with
`code: PAIRING_REQUIRED` and `hint.authPath: pairing_required`, and moves on to
the phone's cloud relay when it has one, which the pairing gate does not cover.

After the app's Settings revoke this runner's pairing, the phone issues a new
token, and the runner keeps it only from a pair over a USB cable or one sent with
`"replace": true`. A different token from any other pair is refused with
`PAIRING_TOKEN_HELD`, since it may come from another device answering as this one.
That refused pair spent its code, so tap Pair in the app again and send the new
code with `"replace": true`.

**Note:** The server always runs in development builds (`__DEV__`); a release
build runs it unless the in-app "Local UI Bridge server" setting turns it off.

### Available Elements

#### Run Cards

| Element ID         | Type      | Description                 |
| ------------------ | --------- | --------------------------- |
| `run-card-{runId}` | pressable | Individual run history card |

**Actions:** `click` (navigates to run details)

**State:** `label` contains workflow name and status

#### Finding Cards

| Element ID                 | Type      | Description             |
| -------------------------- | --------- | ----------------------- |
| `finding-card-{findingId}` | pressable | Individual finding card |

**Actions:** `click` (opens finding details)

**State:** `label` contains finding title and severity

#### Execution Controls

| Element ID             | Type   | Description             |
| ---------------------- | ------ | ----------------------- |
| `execution-stop-btn`   | button | Stop running workflow   |
| `execution-resume-btn` | button | Resume paused workflow  |
| `execution-force-btn`  | button | Force continue workflow |

**Component:** `execution-controls`

**Component Actions:**

- `stop` - Stop the current workflow
- `resume` - Resume a paused workflow
- `force-continue` - Force continue past a waiting point

```python
# Using component action (recommended)
client.execute_component_action("execution-controls", "stop")

# Using element directly
client.click("execution-stop-btn")
```

#### Quick Actions

| Element ID                 | Type   | Description           |
| -------------------------- | ------ | --------------------- |
| `quick-action-rerun-btn`   | button | Re-run last workflow  |
| `quick-action-reload-btn`  | button | Reload configuration  |
| `quick-action-monitor-btn` | button | Change target monitor |

**Component:** `quick-actions`

**Component Actions:**

- `rerun-last` - Re-run the last executed workflow
- `reload-config` - Reload the last loaded configuration

```python
# Re-run the last workflow
client.execute_component_action("quick-actions", "rerun-last")
```

#### Stats Cards (Dashboard)

| Element ID Pattern   | Type | Description             |
| -------------------- | ---- | ----------------------- |
| `stats-card-{label}` | view | Statistics display card |

**Examples:** `stats-card-total-runs`, `stats-card-success-rate`, `stats-card-active-workflows`

**State:** `label` contains the stat name and value

### Common Automation Patterns

**Check if a workflow is running:**

```python
elements = client.get_elements()
stop_btn = next((e for e in elements if e.id == "execution-stop-btn"), None)
is_running = stop_btn is not None and stop_btn.state.visible
```

**Stop a running workflow:**

```python
client.execute_component_action("execution-controls", "stop")
```

**Navigate to a specific run:**

```python
# Find the run card by workflow name
elements = client.get_elements()
for elem in elements:
    if elem.id.startswith("run-card-") and "MyWorkflow" in elem.label:
        client.click(elem.id)
        break
```

**Re-run the last workflow:**

```python
client.execute_component_action("quick-actions", "rerun-last")
```

**Wait for workflow completion:**

```python
import time

def wait_for_completion(client, timeout=300):
    start = time.time()
    while time.time() - start < timeout:
        elements = client.get_elements()
        resume_btn = next((e for e in elements if e.id == "execution-resume-btn"), None)
        stop_btn = next((e for e in elements if e.id == "execution-stop-btn"), None)

        # If resume is visible but stop isn't, workflow is paused/complete
        if resume_btn and resume_btn.state.visible and (not stop_btn or not stop_btn.state.visible):
            return "paused"
        # If neither is visible, no workflow is active
        if (not resume_btn or not resume_btn.state.visible) and (not stop_btn or not stop_btn.state.visible):
            return "completed"

        time.sleep(2)
    return "timeout"
```

### App Structure

```
qontinui-mobile/
├── app/
│   ├── _layout.tsx          # UIBridgeNativeProvider here
│   ├── (tabs)/               # Tab navigation
│   └── run/[id].tsx          # Run details screen
└── src/components/
    ├── runs/RunCard.tsx      # run-card-{id} elements
    ├── findings/FindingCard.tsx  # finding-card-{id} elements
    ├── workflow/
    │   ├── ExecutionControls.tsx  # execution-* elements
    │   └── QuickActions.tsx       # quick-action-* elements
    └── dashboard/StatsCard.tsx    # stats-card-* elements
```
