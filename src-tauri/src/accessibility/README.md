# Accessibility — Adapter Architecture

The `accessibility` module is qontinui's native accessibility layer. It exposes
a unified node/state/pattern model to the rest of the runner and delegates the
platform-specific work to per-OS adapters that all implement
[`PlatformAdapter`](./traits.rs).

## Module layout

```
accessibility/
  mod.rs                  - AccessibilityManager facade, TreeCache, RefManager,
                            FusionEngine, event broadcast.
  connections.rs          - One manager per HTTP client, workflow run and the
                            Explorer (see "Connections").
  traits.rs               - PlatformAdapter trait. The public contract every
                            adapter (including any future JAB adapter) meets.
  model.rs                - UnifiedNode, UnifiedRole, InteractionPattern, etc.
  query/                  - Fluent QueryBuilder and typed-control accessors.
  cache.rs                - Generation-scoped tree cache.
  ref_manager.rs          - Persistent ref IDs at ~/.qontinui/a11y_refs.
  events.rs               - A11yEvent channel types.
  fusion.rs               - Native-tree + DOM-tree fusion engine (reserved).
  interaction.rs          - Shared interaction plumbing.
  integration_test.rs     - Tests against live windows (#[ignore]): Notepad on
                            Windows, two GTK windows on Linux.
  flaui_conformance_test.rs - Conformance suite cribbed from FlaUI.Core.UITests.
  adapters/
    mod.rs                - Platform-gated adapter dispatch (create_platform_adapter).
    uia/                  - Windows UIA (see below).
    atspi_adapter.rs      - Linux AT-SPI2 via atspi + zbus.
    jab.rs                - Windows Java Access Bridge, for Swing/AWT windows.
    java_refs.rs          - The Java references a JAB connection must release.
    dll_calls.rs          - Taking turns with the JAB DLL.
    mouse.rs              - A mouse click at a place on the screen (Windows).
    ax.rs                 - macOS AX via core-foundation FFI.
```

A single `create_platform_adapter()` in `adapters/mod.rs` picks the adapter
for the current target via `cfg`. No runtime OS branching.

## Connections

An `AccessibilityManager` holds one target, one tree and one set of refs, so
two clients that share a manager replace each other's. `connections.rs` holds
the one registry of them, which is Tauri managed state. It gives a client of the
`/a11y/*` routes a manager of its own:

| Request | Connection |
|---|---|
| `POST /a11y/connect` with `own_connection: true` | A new one. The answer carries its `connection_id` |
| `POST /a11y/connect` with a `connection_id` | The same one, moved to the new target |
| Any other route with a `connection_id` | That one |
| No `connection_id` | One connection shared by all such requests |

- An answer to a request with a `connection_id` repeats it.
- An id that is unknown, disconnected or expired gives 404 with code
  `a11y_connection_unknown`. It never means the shared connection.
- An own connection ends on `POST /a11y/disconnect` with its id, or after 15
  minutes without a request. A request still running keeps it open.
- At most 32 own connections are open at once. One more gives 429 with code
  `a11y_connection_limit`.
- A failed first connect leaves nothing behind. A move ends the old connection
  first, so if it fails or its client goes away, the id stays but is
  disconnected until the next successful connect.
- After a failed connect without an id, whether the shared connection still has
  its previous window depends on the adapter: AT-SPI keeps it, UIA disconnects
  first.
- Only the shared connection saves refs to disk; the file is named after the
  backend only.
- A capture on any connection, the shared one included, fails if its root is
  gone. It used to return one empty node on Windows and macOS, and on Linux with
  `include_hidden`.

Inside the runner a connection has no id. It does not expire and does not count
toward the 32:

| Belongs to | Ends |
|---|---|
| The Accessibility Explorer | When it disconnects |
| A workflow run | When the run ends, also by an error, a cancel or a panic |
| A step executor outside such a run | With the executor |

- `LoopController::run` and `execute_dag_workflow` start one connection each time
  they are called and give it to all their step executors, so a capture in setup
  can be used in verification. A stopped run and its resumed one have the same
  task run id but not the same connection.
- A `native_accessibility` capture that names another target than the connected
  one moves there. If it names the connected one and cannot read it, for example
  because the application restarted, it connects once more. This is also so for
  a capture that names no target.
- A capture without a target stays where the run is connected. It reads the
  desktop if the run has not asked for another target yet. If that target could
  not be reached, the capture fails and names it.
- The other actions use the last capture. One that names another target is
  refused, because its ref belongs to the captured target.
- Once a run has moved from one target to another, `click`, `type` and `focus`
  need `a11y_target`: refs start at `@e1` in every capture, so a ref of the
  previous window could name an element of the current one. Workflows that use
  one target only do not need it.
- The durable (Restate) executor has no app handle, so these steps fail there.

Several managers therefore live in one process, and an adapter must keep its
state to itself. The one shared piece is the Java Access Bridge DLL, which is
loaded once, never unloaded, and called by one connection at a time. A capture
takes a turn per call, so it does not hold up the others.
`integration_test.rs` has an ignored test with two AT-SPI managers.

## Windows UIA — split into a directory

The Windows adapter used to be a single 822-line `adapters/uia.rs`. It now
lives as `adapters/uia/` with three files:

```
adapters/uia/
  mod.rs    - Public UiaAdapter. PlatformAdapter impl. UiaBackend trait.
              BackendChoice enum and select_backend selector.
  common.rs - Backend-agnostic helpers: pattern-ID constants, control-type
              mapping, UiaHandleTable, tree-walk (build_node), pattern
              dispatch (interact_with_element), FocusChangedHandler, UiaState.
  uia3.rs   - UIA3 backend: picks CUIAutomation class ID. init_state and
              find_root helpers specific to this backend.
```

This mirrors the proxy-builder pattern already used by `atspi_adapter.rs`:
backend code produces the low-level COM handles, shared code drives them.

## `UiaBackend` trait — what it abstracts

```rust
pub trait UiaBackend: Send + Sync {
    fn name(&self) -> &'static str;
    fn initialize(&self) -> anyhow::Result<(IUIAutomation, IUIAutomationTreeWalker)>;
}
```

The trait is intentionally narrow. UIA2 and UIA3 expose the same Rust
interface types (`IUIAutomation`, `IUIAutomationElement`, `IUIAutomationTreeWalker`)
through the `windows` crate — the only real difference is *which* COM class ID
you pass to `CoCreateInstance` and which `windows` crate feature exposes it.
Moving that one choice behind `initialize()` lets all the real logic (tree
walking, handle bookkeeping, pattern dispatch, event handling) stay in
`common.rs`, unchanged, regardless of backend.

Properties of the trait chosen on purpose:

- `Send + Sync` because adapter code holds the backend across
  `tokio::task::spawn_blocking` boundaries.
- `initialize` is synchronous because COM init must happen on a blocking
  thread anyway; the adapter wraps the call in `spawn_blocking`.
- Find-root, tree-walk, and pattern dispatch are *not* trait methods — they're
  free functions / free impls in `common.rs` / `uia3.rs` that take the
  `IUIAutomation` + `IUIAutomationTreeWalker` produced by `initialize`. That
  keeps the trait surface from ballooning and avoids forcing every backend to
  re-implement identical logic.

## Adding a new UIA backend

1. Add a module under `adapters/uia/`, e.g. `uia2.rs`.
2. Define a struct (e.g. `Uia2Backend`) and impl `UiaBackend` for it. The
   `initialize` body should `CoCreateInstance` whichever COM class ID you
   target (for UIA2 this means a different class plus likely an extra
   `windows` crate feature flag — confirm before implementing).
3. Extend the [`BackendChoice`] enum in `mod.rs` with a variant for the new
   backend.
4. Extend the `match` in `select_backend` to return a boxed instance.
5. Extend the `match` in `UiaAdapter::init_uia` that maps
   `self.backend.name()` back to a `BackendChoice` for the `spawn_blocking`
   hop. (This round-trip exists because `Box<dyn UiaBackend>` is not `Clone`
   but must cross the blocking boundary.)
6. If the backend shares the UIA3 `find_root` call shapes, reuse
   `uia3::find_root`. If not, add a `find_root` next to your backend struct.
7. When the selector grows a non-trivial fall-through strategy (e.g. `Auto`
   mode that retries UIA2 on empty trees), put that logic in
   `adapters/uia/auto.rs` — a file that is intentionally absent today.

## Why UIA2 support is deferred

FlaUI ships dual UIA2 / UIA3 bindings because UIA3 has known WinForms bugs
while UIA2 lacks coverage for some modern apps. Qontinui's scout memo flagged
this as a gap but no concrete WinForms/legacy blocker has hit yet, so landing
a second backend is deferred until one does.

The refactor documented above is the *prerequisite* for that eventual UIA2
addition — it has standalone value even without UIA2 because it replaces the
822-line monolith with focused modules. All the scaffolding (`UiaBackend`
trait, `BackendChoice` enum, `select_backend` selector, `adapters/uia/`
directory layout) is in place so the UIA2 backend can slot in without another
round of restructuring.

No `adapters/uia/uia2.rs` or `adapters/uia/auto.rs` exists yet — that is the
deferred work. `adapters/uia/mod.rs` currently always selects UIA3.
