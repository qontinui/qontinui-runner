# UI Bridge Route Contract

Reference for agents adding new `/ui-bridge/*` HTTP routes to the runner. The
runner has **no fallthrough proxy**: every contract route the SDK declares must
be wired through explicitly, or callers get a 404. This doc carries the
shape / wrapper / classification info that the live route lists can't.

The two authoritative route registries — *do not duplicate these here, link
and diff against them*:

- **Runner manifest** — `route_manifest()` at `mod.rs:312`, exposed live at
  `GET http://127.0.0.1:9876/ui-bridge/_routes`. Concatenates per-family
  `route_entries()` from ~22 submodules.
- **SDK contract** — `UI_BRIDGE_ROUTES: RouteDefinition[]` at
  `ui-bridge/packages/ui-bridge/src/server/types.ts:1182` (190 entries).
  Source of truth for which routes are part of the contract.

## Three implementation classifications

Every `/ui-bridge/*` HTTP route falls into exactly one bucket.

### Runner direct
Handler lives in `qontinui-runner/src-tauri/src/mcp/ui_bridge/<family>.rs`
and is registered via that family's `routes()`, with the static tuple
mirrored in its `route_entries()`. The runner answers the request itself —
typically by calling `ui_bridge_request_sync(...)` into the IPC bridge and
re-shaping the response.

**Pick this when:** the route is part of the documented SDK contract (lives
in `UI_BRIDGE_ROUTES`) and HTTP callers — including agents driving the
runner — need to reach it.

**Canonical example:** `GET /ui-bridge/control/elements`, handler at
`elements.rs:158`, registered in `elements.rs::routes()`, declared in
`elements.rs::route_entries()` at `elements.rs:3047`.

**Files an agent touches:**
- `mcp/ui_bridge/<family>.rs` — handler fn + `routes()` + `route_entries()`
- (optional) `mcp/ui_bridge/routing.rs` — use `add_dual!` for `/control` +
  `/ai` aliasing
- SDK side: `ui-bridge/packages/ui-bridge/src/server/types.ts` +
  `handlers.ts` (or `relay-handlers.ts`)

#### The `effects` family — an SDK passthrough, and the one exception to "re-shaping"

`effects.rs` is Runner-direct but it does **not** re-shape: both its routes
forward to the SDK via `sdk_request` and return its JSON verbatim. Recorded
here because the family was previously undocumented in this file, which is
how `GET /ui-bridge/effects/recent` shipped without an entry.

- `GET /ui-bridge/effects/recent` — recent predicted-vs-observed cycles.
- `POST /ui-bridge/control/component/{id}/action/{action_id}/predict` — ask
  the effect calculus what a component action **will** do, **without
  invoking the handler**. Plan
  `2026-09-04-effect-calculus-joins-the-component-action-registry`, Phase 6.

Both are registered in `effects.rs::routes()` **and** mirrored in
`effects.rs::route_entries()`. The second half is not optional: `mod.rs::
route_manifest()` concatenates the per-family `route_entries()`, and
`cargo test sdk_manifest_routes_are_exposed_by_runner` diffs that manifest
against the SDK's `UI_BRIDGE_ROUTES`. A route in `routes()` alone answers
HTTP while reading as missing to the contract gate — which is exactly the
drift this document exists to prevent.

### Runner outer wrapper
Handler lives in `qontinui-runner/src-tauri/src/mcp/sdk_client.rs`. Path
sits under `/ui-bridge/sdk/<tail>`. The runner forwards over the WS bridge
(`try_ws_dispatch`) or synthesises the response from a snapshot, then falls
back to the SDK's HTTP surface via `sdk_request(...)`.

**Pick this when:** the consumer is a browser-based / WS-transport app that
can't reach the runner's primary `/ui-bridge/control/*` surface directly,
and the route needs the snapshot-synthesis or transport-failover behaviour.

**Canonical example:** `GET /ui-bridge/sdk/component/:id`, `handle_component`
at `sdk_client.rs:1334`. Synthesises the response from `getControlSnapshot`
when the WS dispatcher answers, falls through to `sdk_request` otherwise,
and reuses `build_component_not_found_message` from
`mcp/ui_bridge/component_errors` so the inner `/control/component/:id`
handler and this wrapper emit byte-identical errors (see
`sdk_client.rs:1368-1373`).

**Files an agent touches:**
- `mcp/sdk_client.rs` — handler + `.route(...)` registration in the
  router-builder near `sdk_client.rs:4931`
- (sometimes) `mcp/ui_bridge/component_errors.rs` and the parallel
  `mcp/ui_bridge/<family>.rs` handler, when the two paths must agree on
  error/payload shape

### SDK-only
Declared in `UI_BRIDGE_ROUTES` (`server/types.ts:1182`) but the runner does
NOT expose it. The route only resolves against an SDK-mounted server such
as qontinui-web's `/api/ui-bridge/*` adapter.

**Pick this when:** the route is genuinely useless against the runner — it
operates on SDK-only state with no IPC or snapshot equivalent. Rare. If you
think you need this, reconsider: most of the time you actually want the
runner-direct path with an IPC handler.

**Files an agent touches:** SDK only. The Phase 2a manifest diff
(`sdk_manifest_routes_are_exposed_by_runner`) must be updated to allow-list
the route, otherwise it will fail.

### Runner relay (relay-tab protocol)
Handler lives in `mcp/ui_bridge/relay.rs` and answers from the in-process
`RelayRegistry` (`ApiState.ui_bridge_relay`) — **no IPC to the runner's own
webview and no SDK forward**. This is the runner-hosted implementation of the
web-relay wire contract that the SDK relay client
(`ui-bridge/packages/ui-bridge/src/relay/relay-client.ts`) and the injected
transport (`ui-bridge-inject` CLI) speak, so a temp runner can host injected
tabs without the prod relay + Cognito dependency (plan
`2026-06-12-co-pilot-automation-ui-bridge-remediation.md` item 6a).

Routes (all under the `/ui-bridge` base the inject CLI is pointed at via
`--relay http://127.0.0.1:<port>/ui-bridge`):

- `GET /ui-bridge/commands/stream?tabId=` — SSE command delivery. First event
  `{"type":"connected","tabId":…}`, then command frames
  `{commandId, action, payload, timestamp}`; `: heartbeat` comments every 15s.
- `POST /ui-bridge/commands` — result ingestion
  (`{commandId, success, result, tabId, error?}`). Registered in
  `mod.rs::routes()` chained onto the pre-existing GET (invoke-proxy listing);
  its manifest entry therefore lives in `mod.rs::local_route_entries()`, not
  `relay.rs::route_entries()`.
- `POST /ui-bridge/heartbeat` — registry upsert. **Lenient**, unlike the
  strict web relay: only `tabId` is required; `registrationMetadata`
  (`{userId, sessionId}`) is stored when present. Response carries
  `data.tabRegistered` (live SSE listener present) — the client's
  silent-drop recovery signal.
- `GET /ui-bridge/tabs` — registry listing,
  `{success, data:{count, tabs:[{tabId, connected, isPrimary, lastHeartbeat,
  lastSeen, …}], staleTabEvictMs}}`; this is what `ui-bridge-headless`'s
  `waitForUiBridgeRegistration` polls. Stale tabs (no listener + no sign of
  life for `staleTabEvictMs`) are evicted lazily, on the next registry
  operation. Read the bound against `lastSeen`, never `lastHeartbeat`: a tab
  that connected a stream and never heartbeat has a null `lastHeartbeat` and
  is still evicted on its `lastSeen`. Eviction is inclusive — a disconnected
  tab is dropped once `now - lastSeen` REACHES `staleTabEvictMs`.
  **`staleTabEvictMs` is not the SDK relay's `tabActiveWindowMs`** and neither
  is the retired `staleHeartbeatMs` both once used: the SDK's is a
  non-destructive active-tab freshness window, this one destroys the record.
- `POST /ui-bridge/relay/dispatch` — runner-side command entry point
  (`{tabId?, action, payload?, timeoutMs?}`): queues a frame onto the tab's
  SSE stream and awaits its result POST. With no `tabId` it targets the sole
  connected tab; errors are structured envelopes — `NO_TAB_CONNECTED` 503,
  `AMBIGUOUS_TAB` 409, `TAB_NOT_FOUND` 404, `TAB_DISCONNECTED` 502,
  `TIMEOUT` 504. A pinned dispatch NEVER falls through to another tab (the
  shared-cache silent-fallback bug class from item 1 of the plan).

These are relay ADAPTER routes: the SDK serves them from its nextjs/express
adapters, NOT from `UI_BRIDGE_ROUTES`, so `/tabs`, `/commands/stream`,
`POST /commands`, and `/relay/dispatch` sit in the `runner_only_baseline`
allow-list of `sdk_manifest_routes_are_exposed_by_runner`. `POST /heartbeat`
IS in `UI_BRIDGE_ROUTES` and stays in the bidirectional diff.

**Manual verification recipe** (temp runner + inject CLI):

```bash
# 1. Spawn a temp runner via the supervisor (port 9875), note its port <P>.
#    The build must include relay.rs — supervisor LKG predating this family
#    404s on /ui-bridge/tabs.
# 2. Register an injected tab against it (no auth needed on loopback):
node ui-bridge/packages/ui-bridge-wrapper/dist/inject-cli.cjs \
  --url https://example.com --headless \
  --relay http://127.0.0.1:<P>/ui-bridge
# 3. Confirm registration (the CLI itself polls this and prints the tabId):
curl http://127.0.0.1:<P>/ui-bridge/tabs   # data.tabs[0].tabId, connected:true
# 4. Drive it:
curl -X POST http://127.0.0.1:<P>/ui-bridge/relay/dispatch \
  -H 'Content-Type: application/json' \
  -d '{"action":"discover","payload":{}}'
# 5. Stop the temp runner via the supervisor when done.
```

## When adding a new endpoint

1. Add the route to `UI_BRIDGE_ROUTES` in
   `ui-bridge/packages/ui-bridge/src/server/types.ts:1182`. SDK is source
   of truth for the contract.
2. Implement the SDK handler in
   `ui-bridge/packages/ui-bridge/src/server/handlers.ts` (or
   `relay-handlers.ts` if it relays through the WS bridge).
3. If the route should be reachable via the runner's HTTP API:
   - Pick the matching family file under
     `qontinui-runner/src-tauri/src/mcp/ui_bridge/<family>.rs` (or create
     one and wire it into `mod.rs::routes()` + `route_manifest()` at
     `mod.rs:312`).
   - Add the handler fn.
   - Register in the family's `routes()` AND its `route_entries()` — both,
     not one. The `manifest_matches_route_calls` drift test enforces this.
   - If the route should also be reachable under `/ai/<tail>` for
     semantic-search consumers, use the `add_dual!` macro at
     `mcp/ui_bridge/routing.rs:44` instead of two raw `.route(...)` calls.
4. If the route serves browser-based / WS-transport consumers, add a wrapper
   in `qontinui-runner/src-tauri/src/mcp/sdk_client.rs` under
   `/ui-bridge/sdk/<tail>` and register it in the router builder near
   `sdk_client.rs:4931`.
5. Run both contract tests:
   - `cargo test manifest_matches_route_calls` — internal manifest drift
     (`mod.rs:400`).
   - `cargo test sdk_manifest_routes_are_exposed_by_runner` — SDK ↔ runner
     diff (Phase 2a, sibling of `manifest_drift_tests` in `mod.rs`).
6. If the response shape adds fields, update the per-route serializer.
   Field-allow-list patterns silently drop unknown fields — see Wrapper
   gotchas below.

## Wrapper / transformation gotchas

### `serializeComponent` field allow-list
The runner's component serializer in
`src/hooks/ui-bridge-events/utils.ts:114` (`export function
serializeComponent`) only emits the fields it knows about — its per-action
object literal is a CLOSED list of explicit picks with no spread, so a field
the SDK adds is dropped on the runner side until that literal names it. Grep
`serializeComponent` and update there whenever you add a
`RegisteredComponent` / `ComponentActionDef` field, and widen
`SerializedComponent` in `src/hooks/ui-bridge-events/types.ts` to match.
Same applies to `serializeElement` in the same file.

Two fields have already been swallowed this way and then recovered:

- `scope` (component level) — added at `utils.ts:138`
  (`scope: component.scope ?? "route"`).
- `effect` (per-action safety class, `'read' | 'write' | 'destructive'`) —
  added at `utils.ts:131` (`effect: a.effect`). The Rust mirror
  `qontinui_types::ui_bridge::ComponentActionInfo::effect` had declared the
  field for some time while the runner was still stripping it, so the Rust
  type compiling is NOT evidence the value crosses the boundary. It is
  forwarded UNDEFAULTED on purpose: absent means *unclassified*, and
  substituting `'read'` would let an unjudged destructive action be walked.

**Line numbers above are advisory** — they drift with every edit to
`utils.ts`. The symbol names do not; grep for those. Three checks stand behind
the `effect` half so it cannot silently regress again:

- `scripts/capture-component-effect-fixture.cjs` re-derives the
  `/control/components` body for the fixture components listed in its
  `FIXTURE_SOURCES` by running the real `serializeComponent` over their real
  annotations, and fails when it drifts from
  `crates/runner-repo-tests/tests/fixtures/control-components-effect.json`
  (`node scripts/capture-component-effect-fixture.cjs --update` regenerates).
  Phase 2 added `zone-profile-picker` beside `settings-panel` so that
  `destructive` — the value the annotation exists for — crosses the seam in a
  committed artifact too; before that, only `read` and `write` ever had.
- `crates/runner-repo-tests/tests/repo_lints/component_effect_fixture.rs` deserializes that captured
  body into `Vec<qontinui_types::ui_bridge::UIBridgeComponent>` and asserts
  every annotated effect survives, that all three `IrEffect` variants are
  represented, and that an action with the `effect` key REMOVED still
  deserializes as `None` rather than a fabricated default.
- `scripts/contract-smoke.ps1` "Probe 2b" asserts the same thing against a
  LIVE runner, on BOTH `serializeComponent` call sites
  (`/control/components` and `/control/component/:id`). Unlike the `scope`
  probe beside it, 2b FAILS rather than SKIPs when the fixture component is
  missing — a probe that can only skip cannot go red, and going red is the
  whole point of this pair. It brings its own fixture rather than hoping for
  one: the SDK unregisters a component on unmount, so the probe first drives
  `POST /control/activate-tab/settings` and then polls for the registration.
  Its verdict logic is `scripts/lib/effect-probe.ps1`, mutation-tested with
  no runner by `scripts/tests/test-effect-probe.ps1` (the live half only runs
  on the Windows-gated CI lane, so the decision would otherwise never be
  observed failing anywhere).

### The `effect` classification rubric (how an author picks a value)

The field above only carries a value; this section decides WHICH value. It is
the runner's binding rubric — plan
`2026-09-04-effect-calculus-joins-the-component-action-registry`, Phase 2,
which annotated all 60 registered component actions against it.

Two vocabularies meet here and they do not obviously agree, so read the
resolution before classifying anything.

**Vocabulary A — the schema's three values.** `IrEffect`
(`qontinui-schemas/rust/src/ir.rs`), mirrored as the SDK's `IREffect`:

| value | the schema's own definition |
|---|---|
| `read` | *"Query or navigate; no persistent state change."* |
| `write` | *"Modifies persistent state, but is reversible (or has an undo)."* |
| `destructive` | *"Irreversible state change — delete, send, charge, deploy."* |

**Vocabulary B — the policy test.** Served policy `operating-rules`
`what-makes-an-action-destructive` scores three INDEPENDENT dimensions, and
says not to collapse them because the collapse is where the misjudgements come
from:

1. **Can the information be reconstructed?** Not "is there an undo control" —
   after the undo, could an observer tell the action happened? Restoring a
   CONTAINER is not restoring its CONTENTS.
2. **Who owns the state?** Yours-this-session / this machine's / the fleet's /
   an external party's. A reversible action against someone else's in-flight
   work outranks an irreversible one against your own scratch.
3. **Would the loss be noticed, and when?** Silent AND irreversible is the
   worst quadrant available.

#### The resolution: `read` is about PERSISTENCE, not about immutability

The two vocabularies read as if they conflict on the ordinary case of a view
toggle, and a classifier must not be left to guess. They do not conflict —
dimension 1 asks what INFORMATION is at risk, and a view toggle puts none at
risk. The schema's `Read` is defined as *"no **persistent** state change"*, so:

> **An in-memory view toggle is `read` — even though it mutates something.**
> Opening a dialog, expanding a disclosure, scrolling, selecting a node,
> switching which page is displayed, hiding a filter panel: all `read`. The
> mutation is confined to what is DISPLAYED, nothing is persisted, and after
> the toggle back an observer cannot tell it happened.

The line that decides the near cases is **display state vs. staged input**:

- **Display state** — which information is on screen. Classify `read`.
- **Staged input** — a value a LATER action will consume (a form field, a
  selected mode, a search query). Mutating it changes what a subsequent
  invocation does, and the operator's typed content is not reconstructible.
  Classify `write`, even when nothing is persisted.

Worked pair from this codebase, both of which flip a "current tab" number:

- `setup-wizard.go-to-step` is `read` — its handler flips in-memory view state
  and its own description says the persisted `setup_completed` setting is
  untouched.
- `settings-panel.switch-tab` is `write` — `Settings.tsx` persists `activeTab`
  to `instanceStorage` in an effect on every change, so the same-looking
  mutation IS persistent.

Two more inherited rules, from the SDK's `core/action-effect.ts`, which this
rubric does not restate so much as adopt: discarding **unsaved** input
(`reset`, `clear`) is `write`, not `destructive` — it restores declared
defaults and is undone by typing again; and `submit` is `write` by default,
with the irreversible instance declaring itself.

#### Promotion to `destructive`

Promote when ANY of these holds — they are the three dimensions, not a
checklist to satisfy jointly:

- **Dim 1** — something the action destroys cannot be reconstructed by undoing
  it. Includes the container/contents trap: `close-empty-terminal-windows`
  closes OS windows *and* prunes their persisted records, and reopening a
  window does not bring back what was in it.
- **Dim 2** — the state belongs to the machine, the fleet, or an external
  party rather than to this view. `start-process` / `stop-process` /
  `restart-process` and `projects.*.open` all reach `start_managed_process`,
  which is real OS process lifecycle. Spawning an autonomous agent
  (`create-ai-session`, `create-best-account`, `projects.card-*.fix-this`) puts
  the operator's repositories under another writer.
- **Dim 3** — the loss is silent. `zone-profile-picker.save-profile`
  overwrites an existing profile of the same name with no confirmation, and
  `load-profile` replaces the live labels, notes, pins **and
  `autoApprovePatterns`** — an auto-approve allow-list — without saving what it
  replaced.
- **Unbounded effect** — the action takes a parameter that decides its own
  blast radius. `create-with-command` auto-types an arbitrary shell command
  into N shells; nothing about the action bounds what that command does.

#### Two mechanical rules

**Fail closed.** The policy's operational rule is that *an action whose effect
you have not ESTABLISHED is destructive until you establish it.* On the
authoring side that means: an action you could not read to the bottom does not
get a cheerful `read`. Read the handler, or annotate `destructive` and say why.

**Classify per CALL SITE, never per action id.** Ids collide across components
by design — `refresh` on three components, `open` / `work-on-it` on both
`projects.card-*` and `projects.detail`, `create-plain` (launch menu) vs.
`create-plain-terminal` (page) — and the same id classifies differently
depending on what its handler reaches. Do NOT add an id-keyed default table:
the SDK's `STANDARD_ACTION_EFFECTS` verb map is deliberately a CONSUMER-side
default applied by `resolveActionEffect`, never a projection, precisely so an
absent annotation stays legible as *unclassified* rather than becoming a
fabricated declaration. No verb in that map can ever yield `destructive`, so a
map-derived value is never evidence anyone judged the action.

#### The coverage floor

`src/lib/ui-bridge/action-effect-coverage.test.ts` walks every
`useUIComponent({ ... })` registration in `src/` and fails when any action
lacks an `effect`, so the annotation set cannot silently regress as components
are added. It is a static (AST) walk rather than a mount-based one on purpose —
mounting these 18 components needs Tauri IPC, React contexts and a DOM, and a
walk that covers only the components it managed to mount would report green
while measuring a subset [policy: `testing` `coverage-is-enumerated-not-salient`,
`a-green-run-must-prove-it-ran`]. The test therefore also asserts non-vacuity
floors on the number of components and actions it found.

### Query-parameter parsing is per-handler discrete
The runner reads query params one-by-one in each handler. New SDK query
params are silently ignored unless explicitly added. Example: the
`revealsAny` filter is read at `elements.rs:158`
(`query.get("revealsAny").cloned()`) and applied at `elements.rs:211-226`.
A new `?fooFilter=bar` will not work until a parallel `query.get("fooFilter")`
line lands in the same handler.

### Per-tab routing (`?tabId=`) is a thread-through, not a route
The SDK relay (qontinui-web's `/api/ui-bridge/*`) supports pinning a `/control/*`
command to a specific connected browser tab via `?tabId=<id>` (UI Bridge Item
#4). When two relays/tabs are connected (e.g. two operator machines driving the
same dashboard), the default dispatch targets the relay's `primaryTabId`, which
flips to whichever tab registered last - so a command can route to the wrong
session. `tabId` is **a query param on existing routes, not a new route**, so it
does NOT touch `route_entries()` / the manifest tests; but per the discrete
query-parsing rule above, each `/ui-bridge/sdk/*` wrapper must forward it
explicitly or it silently drops.

Wired today in `sdk_client.rs`:
- `handle_element_action` (`/ui-bridge/sdk/element/:id/action`) - reads
  `tabId`/`targetTabId`/`tab_id`/`target_tab_id` from `SdkActionQueryParams`,
  carries it as `targetTabId` in the WS payload AND as `?tabId=` on the HTTP
  path (`append_tab_id_query`).
- `handle_snapshot` (`/ui-bridge/sdk/snapshot`) - same, for pinning a snapshot
  to a non-primary tab.
- `handle_tabs` (`/ui-bridge/sdk/tabs`) - forwards `?activeOnly=true` /
  `?detailed=true` so callers can discover the live `tabId` (each entry carries
  `tabId`, `isPrimary`, `isActive`, `lastHeartbeat`) before pinning.
- Body-POST wrappers that forward the request body verbatim (`handle_discover`
  for `find`, `handle_page_navigate`, the `clickByText`/`typeInto` convenience
  handlers) need no Rust change: a caller supplying `{"tabId":"..."}` in the
  body is threaded by the SDK's universal `relayCommand` -> `extractTabRouting`.

An unknown/stale `tabId` is rejected by the relay with a structured
`{success:false, code:"TAB_NOT_FOUND"|"TAB_STALE", ...}` envelope (NOT a silent
fall-through to the primary tab); the runner forwards it verbatim.

### Per-window routing (`?windowLabel=`) targets a pop-out runner window
`tabId` (above) pins a command to a remote browser *tab* via the relay.
`windowLabel` is the **local** analog: it targets one of THIS runner process's
own Tauri webview windows — the main window or a pop-out terminal window
(`plans/2026-06-03-runner-popout-terminal-windows.md`). Discover the live labels
via `GET /ui-bridge/control/runner-windows` (each entry carries `label`, `kind`,
`title`); omitting `windowLabel` targets `"main"`, byte-identical to single-window
behavior.

Mechanics (`mcp/ui_bridge/request.rs`): `ui_bridge_request_sync` is the single
chokepoint — it pulls an optional `windowLabel` field out of the request payload
(`split_target_window`), routes the emit to that window's webview, and the
composite `(windowLabel, requestId)` pending key plus the frontend listener's
own-label filter (`useUIBridgeEventHandler.ts`) keep the round-trip unambiguous.
Two thread-through styles, mirroring the `tabId` split:
- **Verbatim-`Value`-body handlers** need no change — a caller including
  `{"windowLabel":"term-1"}` in the body flows straight to the chokepoint
  (e.g. `assert_element`, `batch_actions`, the `ai.rs` handlers).
- **Typed-struct handlers** drop unknown fields, so they read `windowLabel`
  explicitly and re-stamp via `request::target_window_payload`. Wired today:
  `get_elements` (`?windowLabel=`) and `execute_action`
  (`ActionQueryParams.window_label`, which also scopes its pre/post detector and
  disabled-state queries so the element id resolves in the right window's
  registry). Rust callers holding a label call `ui_bridge_request_sync_in_window`.
- **Component actions** — `POST /control/component/{id}/action/{action_id}`
  (`elements.rs`) and its sibling `…/{action_id}/predict` (`effects.rs`) take
  `?windowLabel=` from the QUERY only (empty = absent), stamped by
  `component_action_ipc_payload` / `predict_ipc_payload` via
  `target_window_payload`. A body `windowLabel` is NOT a route: the flat body
  keys are the action's params, and `move-terminal-to-window` declares
  `windowLabel` as its own param, so it is left in `params` untouched. The WS fast path (`try_ws_dispatch_for_app`) stays
  window-agnostic and receives the payload without the label: it reaches an
  external SDK app registered under the component id, never a runner window.
  This is how an agent reads or drives a pop-out's own component actions, e.g.
  `terminal-page/action/get-roster-resync-stats?windowLabel=term-2`. (Plan
  2026-11-23-runner-terminal-page-popout-ui-bridge-and-resync-lag, D2.)
- **Read/convenience family** — `find-by-text`, `click-by-text`,
  `click-by-selector`, `read-value`, `type-into` (`elements.rs`) read an optional
  `windowLabel` **body** field. Omitting `windowLabel` is byte-identical to the
  single-window default. (Phase 4, plan 2026-06-07-multi-window-sdk-automation.)
  `find-by-text`, `click-by-text`, `click-by-selector` and `read-value` evaluate
  no JS: they dispatch an IPC request to the SDK's primitive, with a payload
  built by `elements::text_action_ipc_payload` (or, for `read-value`,
  `elements::read_value_ipc_payload`), which hoists `windowLabel` to the
  chokepoint and forwards only the route's params. The relay
  `/sdk/page/read-value` fallback builds its payload with
  `read_value_ipc_payload` too, so both doors send one request shape.
  `type-into` evaluates JS through `helpers::evaluate_js_expression_in_window`,
  which routes the IPC `page_evaluate` to that window (no main-window
  direct-eval fallback for pop-outs — that path is main-coupled).
  `type-into` is the one two-step member: it evaluates only a RESOLUTION
  expression, then dispatches the value mutation as `execute_action` `type`
  through `ui_bridge_request_sync_in_window` with the same label, so the SDK's
  `applyValueMutation` stays the single implementation of typing. `text` is
  required and must be a string (no `""` default), a miss is HTTP 400 rather
  than a 200 carrying `typed: false`, and the success payload is the SDK's
  declared `{typed, element}` plus `index` — the old `valueLength` field is
  gone; read a value back with `POST /control/page/read-value`.
  `type-into`, the family's one JS-evaluating member (plus `POST /control/page/summary`), parses the
  evaluated result through `helpers::parse_eval_result`. **An unparseable
  result is HTTP 500**, naming the route and echoing the offending text — it
  is a runner-side failure, not a result. These routes used to answer HTTP 200
  `success: true` carrying `{"clicked"|"found": false, "error": "Parse error"}`,
  which told the caller the click had succeeded and named neither the route nor
  the cause. Note this arm is reachable in normal operation: the direct-WebView
  fallback in `evaluate_js_expression` returns whatever string the WebView
  produced, including `undefined` from a swallowed exception.

> **Resolved misses on this family:** `find-by-text`, `click-by-text`,
> `click-by-selector` and `read-value` dispatch the relay's IPC request
> (`find_by_text` / `click_by_text` / `click_by_selector` / `read_value`) to the
> SDK's §4.6-gated primitives. A miss is HTTP 400 (`ELEMENT_NOT_FOUND`), not
> HTTP 200 `clicked: false`; content inside a `data-bridge-redact` boundary is
> never matched, and a click echo is scrubbed to `[REDACTED]`. `click-by-text`
> rejects `index` with a 400 (the primitive clicks the first rendered match, or
> the first match when none is rendered). A click response is
> `{clicked, element:{tag,text,rect}, actuation}`; a non-integer or negative
> `index` on `click-by-selector` / `read-value` is a 400 naming it. A click the
> SDK refuses dispatches nothing: 400 `ELEMENT_NOT_VISIBLE` or
> `ELEMENT_NOT_ENABLED`, and 409 `ACTION_REJECTED` when another element covers
> the target. The element-action route answers a refused click the same way.
> Its `setFiles` action carries the files in the request body, which axum caps
> at 2 MiB, so about 1.5 MB of file bytes as base64.
> Only `type-into` still evaluates injected JS (a resolution expression).

An unknown `windowLabel` (no such window — e.g. a pop-out that already closed)
returns an immediate, structured error naming the missing window and the
`runner-windows` discovery route, rather than emitting an event every window
filters out by label and making the caller wait the full IPC timeout.

### Status-code mapping is explicit
Default `Json` responses are 200. The SDK's `expect`-style endpoints return
422 on predicate timeout — `ui_bridge_expect_element_handler` at
`elements.rs:2815` returns the predicate result via `ApiResponse` and must
map timeout → 422 itself; the framework will not derive this from the body
shape. Any new SDK endpoint with a non-200 success status needs the same
explicit `(StatusCode, Json<...>)` return tuple.

### Vision capture bytes: `url`, or `inline: true`
`CaptureResponse` (returned by `/vision/capture`, `/vision/annotate`,
`/vision/raw`, and inside `/vision/diff`) carries **`url`**, the relative HTTP
path `/ui-bridge/vision/cache/<sha256>` that serves the encoded bytes
(`vision_capture_access::cache_url`). It is relative so it works through every
door — loopback, relay, remote; resolve it against the runner origin. There is
no host file path in the response.

`capture`, `annotate` and `raw` accept **`inline: true`**, which adds `base64`
(standard alphabet) to the same response. Inline is capped at 5 MiB
(`vision_capture_access::INLINE_MAX_BYTES`, the Claude vision input ceiling the
default `claude_vision_v1` contract keeps under). Over the cap the request
gets **413** with `code: "INLINE_TOO_LARGE"` and `hint: {url, bytes, maxBytes}`
— never a truncated string; the capture is still cached, so follow `url`.
`inline` is taken off the request before the cache key is composed, so it never
splits a cache entry.

`sha256` is the hash of the cache **key** (`v=1|mut=<mutation_id>|req=<request>`),
**not** of the image bytes: two identical images captured under different keys
have different values. Do not use it as a content hash.

The cache lives in the runner's instance-scoped DataLocal directory —
`<data_local>/com.qontinui.runner/vision_cache`, under the instance root for a
subject runner and at `<data_local>/com.qontinui.runner/instance-<name>/vision_cache`
for a named secondary (`instance::scope_path` applied to
`instance_env::runner_data_local_base`, then `vision_cache` joined). It is never
the source checkout or the process CWD. An unresolvable base panics while the
API router is built: the panic is logged and the HTTP API never comes up, but
the runner process itself keeps running. `tmp_vision_cache/` is only ever written by runner builds that
predate this.

### 404 discriminator: route fallback vs resource not found
Both kinds of 404 carry a structured JSON envelope, so the body's presence
discriminates nothing; its `code` and `error` do.

- A **genuinely unregistered** route is answered by the router fallback
  (`mcp_api::not_found_handler`) with
  `{success:false, code:"NOT_FOUND", error:"No route for <METHOD> <path>…"}`.
  For a `/ui-bridge/*` path the message appends a discovery hint
  (`GET /ui-bridge/_routes`, `GET /ui-bridge/commands`). For a route the UI
  Bridge deliberately deleted (`mcp/ui_bridge/removed_routes.rs`,
  `REMOVED_UI_BRIDGE_ROUTES` — the old screenshot / element-image /
  stuck-screen / `/ai/media/*` and `/sdk/ai/media/*` family), the message first says the route was
  removed and names the replacement, `POST /ui-bridge/vision/capture` (bytes at
  `GET /ui-bridge/vision/cache/{sha256}`). Status stays 404 and code stays
  `NOT_FOUND` either way.
- A **route-matched, resource-not-found** 404 from a `:param`/`{name}` route
  comes from the handler itself and never begins its `error` with
  `No route for` (e.g. `ELEMENT_NOT_FOUND`, "Component not found").

Consumers (and `scripts/contract-smoke.ps1`'s walk classifier) treat
"`code == NOT_FOUND` and `error` starts with `No route for`" as unregistered,
and any other structured envelope on a `:param` route as route reachable. New
not-found handlers must return a structured envelope and must not phrase their
`error` as `No route for …`, so this stays a reliable signal.

## Element-id discovery

Element ids are **auto-generated from text content**, not from a stable
component name. An SDK plan that uses `reveals: ["promote-to-worktree-*"]`
will not match a button rendered as `button-promote-this-session-into-an-i-1`.
Globs in `reveals` arrays must be authored against actual registered ids,
not aspirational names.

**Discovery recipe:**

```bash
curl http://127.0.0.1:9876/ui-bridge/control/elements | jq '.data[] | .id'
```

Run against the page in question (or a temp runner spawned via the
supervisor — see `qontinui-supervisor/CLAUDE.md` for the spawn-test
payload), then grep for the substring you expect. The id you see in the
response is the canonical id.

`reveals` is a **gating annotation**, not a name pattern.
`button-browse-claude-code-sessions` declares which families it gates
(e.g. `button-session-{id}`, `button-resume-claude---resume-{prefix}-0`).
The gating IDs do NOT have to share the gating button's naming convention,
and a `reveals` glob authored to look like the gate's own id will silently
match nothing.

## Discoverability & ergonomics (driving the control API by hand)

Friction captured while an agent drove the control API to verify a rendered
page (plan `2026-06-06-ui-bridge-control-discoverability-friction`). Read this
before reaching for a hand-rolled workaround — the affordance you want probably
already exists.

### Base path: `/control/*` redirects to `/ui-bridge/control/*`
The control surface is mounted under the `/ui-bridge` prefix. A bare
`/control/tabs` used to 404 with nothing naming the right prefix. It now
**308-redirects** to `/ui-bridge/control/tabs` (`mod.rs::control_prefix_redirect`,
registered as `.route("/control/{*path}", any(...))`). 308 preserves method +
body, so `POST /control/page/evaluate` works through the redirect. The redirect
route is deliberately NOT in `route_manifest()` — its path isn't under
`/ui-bridge/`, so the drift-test regex never sees it; adding it would make the
test flag an unregistered manifest entry.

### `page/evaluate` 422 already names the expected field
The body field is `expression`. Sending `script` / `code` / `js` deserializes
to a `JsonDataError` (missing required `expression`) → **422 whose
`suggestions` array literally names the field**: `"Required field: \`expression\`
(JavaScript string). …"`. Read the `suggestions` array, not just `error`. This
is wired via `PageEvaluateRequest`'s `RequestHints::shape_error_suggestions`
(`page.rs:173`) surfaced by `envelope.rs::envelope_422_with_hints`. There is
intentionally no `script` alias — the hint already closes the discoverability
gap, and an alias would add a permanent special case to a typed request.

### Reading visible page text (esp. unregistered plain-JSX)
`GET /ui-bridge/control/snapshot` returns only **registered** UI Bridge
components (`useUIComponent`), so a panel rendered as plain JSX shows nothing
there. To answer "did my panel render?":
- **`POST /ui-bridge/control/page/summary`** now returns a `bodyText` field —
  the whole page's `document.body.innerText`, trimmed and capped at 8000 chars
  (`page.rs::ui_bridge_page_summary_handler`) — alongside the structured
  headings/buttons/inputs/links digest. One call, no hand-rolled evaluate.
- **`POST /ui-bridge/control/page/read-value`** (`elements.rs`,
  `ui_bridge_read_value_handler`) reads one selector's `textContent`/`value`
  by dispatching the `read_value` IPC request to the SDK's `readValuePrimitive`
  (`src/hooks/ui-bridge-events/readValueRequest.ts`), the same implementation
  the relay `/sdk/page/read-value` serves. The SDK owns the §4.6 verdict: a
  password input or anything inside `data-bridge-redact="true"` reads back
  `[REDACTED]` (length 0), never the raw value. Redaction is judged on the
  selected element and its ancestors: selecting a NON-redacted container whose
  descendant sits inside a boundary still returns that descendant's text (an
  SDK limit). The route no longer has the direct-WebView fallback: it needs the
  live frontend IPC listener, like the relay door. Response shape is
  `{value, length, totalMatches, values?}`; the older `found/tag/type/
  placeholder/disabled/readOnly` fields are gone.
- **`find-by-text`** (`elements.rs`, `ui_bridge_find_by_text_handler`) locates elements by visible text through the SDK's `findByTextPrimitive` (relay `find_by_text`); redacted elements are dropped. Each hit is `{index, tag, text, rect, disabled, visible}`, with `tag` lowercase; the old `id` field is gone. `tag` is a bare tag NAME, which the SDK `CSS.escape`s. `"*"` or empty means any tag, and a compound selector such as `button.primary` or `[role=button]` matches nothing (find-by-text gives `count: 0`, click-by-text a 400), so use `click-by-selector` for those. On the runner-webview IPC fallback, the relay click doors validate `index` the same way the HTTP doors do. A connected SDK app that answers `/sdk/page/click-by-*` first applies its own handler's rule.

### `page/evaluate` result envelope: ONE discriminated shape, always
`data` is always `{value, type}`, where `type` is one of
`scalar | object | null | undefined | function`. There is no opt-in and no
opt-out. The retired default varied the envelope by result type (scalars
boxed as `{success, result:{value}}`, objects bare), which broke naive
`data.result.value` parsing, and it reported an expression returning
`undefined` as a bare `{}` — `success: true` with the `value` key dropped by
JSON serialisation, indistinguishable from an empty object. The `type` tag is
what makes "returned undefined" readable. An `unwrap` field on the request is
accepted and ignored (no `deny_unknown_fields`), so old callers keep working.
The direct-eval fallback emits the same shape plus `source: "direct_eval"`.

### Scroll actions fail honestly: `NO_SCROLL_EFFECT`, scroll-aware `alreadyVisible`, `page/scroll` targets
Behavior of the in-page bridge (qontinui/ui-bridge#418, plan
`2026-11-19-ui-bridge-scroll-actions-must-not-report-success-without-scrolling`).
The runner adds no code for it: `/control/page/scroll` is forwarded to the page
as the raw JSON body over the `scroll_page` IPC dispatch
(`misc.rs::ui_bridge_scroll_page_handler`; `untargeted_element("scroll")` is only
its journey-ledger classification), so the body and the result pass through
unchanged. A runner
build serves the new behavior once it bundles a ui-bridge containing #418.

- **`NO_SCROLL_EFFECT`.** Element `scrollIntoView` and element `scroll` return
  `success:false` with code `NO_SCROLL_EFFECT` (top-level `code` and
  `failureDetails.errorCode`; `scroll` carries `scrollInfo` before/after in
  `failureDetails.context`). `scrollIntoView` fails when the element is not
  visible after the call (an ancestor that moved but left it hidden still
  fails); an already-visible element returns `alreadyVisible:true` without a
  native call. Plain element `scroll` fails when the position did not change,
  including at a boundary. Success is measured after the scroll settles.
- **`alreadyVisible` semantics.** `scrollIntoView` reports `alreadyVisible:true`
  (and calls nothing) only when the element is inside the window AND inside the
  clip box of every clipping ancestor (`overflow` auto/scroll, or hidden/clip
  with overflowing content). The old check compared against the window only, so
  an element clipped by an inner scroll container read as visible. The result
  also carries `visible` (visible after the call).
- **`page/scroll` targets a container.** The body takes optional `selector` or
  `elementId` (alongside `top`/`left`/`smooth`) naming the container to scroll;
  `elementId` is looked up in the registry first. A missing container fails
  `ELEMENT_NOT_FOUND`; a named container that does not move fails
  `NO_SCROLL_EFFECT`. These two carry a top-level `code` and `error` only (plus
  `container`/`before`/`after`/`changed:false` for `NO_SCROLL_EFFECT`), no
  `failureDetails`. With neither field the historical shape is kept: the
  page's own scroll container, `success:true`, `changed:false` when it cannot
  move. `container` in the result is `viewport`, `body` or `element`.
- **`click` on a `<details>`.** The element-action `click` is retargeted to the
  element's first direct-child `<summary>`; a `<details>` with no `<summary>` is refused with
  an error naming the `toggle` action as the route.

## Contract test surface

- **Internal manifest drift** — `cargo test manifest_matches_route_calls`
  (`mod.rs:400`). Catches "added a `.route(...)` call, forgot to update
  `route_entries()`" or vice versa within the runner crate.
- **SDK ↔ runner diff** — `cargo test sdk_manifest_routes_are_exposed_by_runner`
  (Phase 2a, sibling of `manifest_drift_tests` in `mod.rs`). Catches "SDK
  added a route, runner returns 404".
- **Behavior smoke** — `scripts/contract-smoke.{sh,ps1}` (Phase 2b).
  Spawns a temp runner, hits each route, asserts response shape and status
  code. Catches the deeper field-stripping / query-param-drop bugs the
  manifest diff can't see.
- **Live manifest endpoint** — `GET http://127.0.0.1:9876/ui-bridge/_routes`
  returns the runner's actual registered route list. Useful for
  spot-checking what a running build exposes versus what this doc claims.
