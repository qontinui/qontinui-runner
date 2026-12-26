#!/usr/bin/env node
// Regression tests for validate-ws-actions.mjs's extractors and CLI.
//
// Uses Node's built-in `node:test` runner (vitest only globs `src/**`), like
// the other scripts/__tests__ files. Run with:
//   node --test scripts/__tests__/validate-ws-actions.test.mjs
//
// The fixture sdk_client.rs.txt holds one handler per call shape the extractor
// has to recognise. Each was missed by an earlier version of the patterns, and
// a miss is silent: the action-vocabulary doc just loses rows and the
// `missing=` check runs over an incomplete set. The cases:
//   (a) `dispatch_app_request_typed(` and `dispatch_app_request_by_id(` sites
//   (b) handlers declared `pub(crate) async fn` / `pub async fn`
//   (c) a `/// METHOD /path` line followed by further `///` lines
//   (d) the CLI's missing-handler check seeing the (a) sites
//   (e) a handler with several dispatch arms (one row per distinct action)
//   (f) wrapper call sites whose type arguments nest (`<Array<T>>`), hold an
//       arrow's `=>`, or span lines — inline sources, below
// The fixtures carry a `.txt` suffix so no repo hook treats them as Rust or TS.

import test from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import {
  buildDocSection,
  extractRouteTable,
  extractRunnerActions,
  extractWrapperActions,
} from "../validate-ws-actions.mjs";

const __filename = fileURLToPath(import.meta.url);
const __dirname = dirname(__filename);
const SCRIPT = resolve(__dirname, "..", "validate-ws-actions.mjs");
const FIXTURES = resolve(__dirname, "..", "tests", "fixtures", "validate-ws-actions");
const SDK_SRC = readFileSync(join(FIXTURES, "sdk_client.rs.txt"), "utf8");
const RELAY_SRC = readFileSync(join(FIXTURES, "relay-handlers.ts.txt"), "utf8");

const ALL_RUNNER_ACTIONS = [
  "byIdAction",
  "crateVisibleAction",
  "legacyAction",
  "longDocAction",
  "plainAction",
  "publicAction",
  "typedAction",
  "undocumentedAction",
];

test("extractRunnerActions sees every dispatch entry point", () => {
  assert.deepEqual([...extractRunnerActions(SDK_SRC)].sort(), ALL_RUNNER_ACTIONS);
});

test("(a) _typed and _by_id sites are runner actions", () => {
  const actions = extractRunnerActions(SDK_SRC);
  assert.ok(actions.has("typedAction"), "dispatch_app_request_typed( site missed");
  assert.ok(actions.has("byIdAction"), "dispatch_app_request_by_id( site missed");
  // The _by_id form's second argument is the app id, never the action.
  assert.ok(!actions.has("app_id"));
});

test("extractWrapperActions reads the relay vocabulary", () => {
  assert.deepEqual(
    [...extractWrapperActions(RELAY_SRC)].sort(),
    [...ALL_RUNNER_ACTIONS, "wrapperOnlyAction"].sort(),
  );
});

test("extractWrapperActions reads liveRelayRead sites, generic or not", () => {
  const src = [
    "async function liveRelayRead<T>(action: string) {}",
    "const live = await liveRelayRead<ConsoleErrorsResult | GroupedResult>(",
    "  'getConsoleErrors',",
    "  cleaned,",
    ");",
    "await liveRelayRead('getRenderLog', {});",
  ].join("\n");
  assert.deepEqual([...extractWrapperActions(src)].sort(), ["getConsoleErrors", "getRenderLog"]);
});

// ---------------------------------------------------------------------------
// (f) Type arguments of any depth. The old `(?:<[^>]*>)?` stopped at the first
// `>`, so a nested generic dropped its action from the vocabulary. Each case
// names the literal it must (or must not) extract.
// ---------------------------------------------------------------------------

function wrapperActions(src) {
  return [...extractWrapperActions(src)].sort();
}

test("(f) depth-2 type arguments: liveRelayRead<Array<T>>", () => {
  const src = "const live = await liveRelayRead<Array<T>>('getX', {}, routing);";
  assert.deepEqual(wrapperActions(src), ["getX"]);
});

test("relayCommandNamingTab is read like relayCommand, plain or with type arguments", () => {
  const src = [
    "return relayCommandNamingTab('summarizeDiff', request, ctxOpts(context));",
    "return relayCommandNamingTab<Foo<Bar>>('getSemanticDiff', {}, ctxOpts(context));",
  ].join("\n");
  assert.deepEqual([...extractWrapperActions(src)].sort(), ["getSemanticDiff", "summarizeDiff"]);
});

test("(f) depth-3 type arguments: relayCommand<Record<string, Foo<Bar>>>", () => {
  const src = "return relayCommand<Record<string, Foo<Bar>>>('getY');";
  assert.deepEqual(wrapperActions(src), ["getY"]);
});

test("(f) an arrow's => inside the type arguments does not close them", () => {
  const src = [
    "await liveRelayRead<(x: A) => B>('getZ');",
    "await relayCommand<Map<string, (e: Entry<K>) => Promise<V>>>('arrowInNested', {});",
  ].join("\n");
  assert.deepEqual(wrapperActions(src), ["arrowInNested", "getZ"]);
});

test("(f) type arguments spanning lines", () => {
  const src = [
    "const relayed = await relay.queueCommand<{",
    "  passed: boolean;",
    "  observedState: { state: Record<string, unknown> | null } | null;",
    "}>('multiLineObjectType', payload, opts);",
    "const rows = await relayWithFallback<",
    "  Array<Row>",
    ">('multiLineBrokenList', {}, [], context);",
  ].join("\n");
  assert.deepEqual(wrapperActions(src), ["multiLineBrokenList", "multiLineObjectType"]);
});

for (const [shape, src, action] of [
  [
    "relayCommand",
    "relayCommand<Record<string, Foo<Bar>>>('nestedRelayCommand', {})",
    "nestedRelayCommand",
  ],
  [
    "liveRelayRead",
    "liveRelayRead<Array<Entry>>('nestedLiveRelayRead', {}, routing)",
    "nestedLiveRelayRead",
  ],
  [
    ".queueCommand",
    "relay.queueCommand<Map<K, Set<V>>>('nestedQueueCommand', cleaned, o)",
    "nestedQueueCommand",
  ],
  [
    "relayWithFallback",
    "relayWithFallback<Array<Rec<string>>>('nestedFallback', {}, [], c)",
    "nestedFallback",
  ],
]) {
  test(`(f) the ${shape} call shape accepts nested type arguments`, () => {
    assert.deepEqual(wrapperActions(src), [action]);
  });
}

test("(f) the two relay-handlers.ts sites the old pattern missed", () => {
  // Verbatim shapes from ui-bridge relay-handlers.ts (getIdleStatus is also
  // called plainly there, which hid the first; expectElement is not).
  const src = [
    "const idleResp = await relayCommand<NonNullable<StateSummary['idleSignals']>>(",
    "  'getIdleStatus',",
    "  {},",
    "  ctxOpts(context)",
    ");",
    "const relayed = await relayCommand<{",
    "  passed: boolean;",
    "  observedState: { registered: boolean; state: Record<string, unknown> | null } | null;",
    "  durationMs: number;",
    "}>('expectElement', { id, request }, ctxOpts(context));",
  ].join("\n");
  assert.deepEqual(wrapperActions(src), ["expectElement", "getIdleStatus"]);
});

test("(f) a string-literal type holding < or > does not unbalance the list", () => {
  const src = "relayCommand<Tagged<'a>b', '<'>>('stringLiteralType', {});";
  assert.deepEqual(wrapperActions(src), ["stringLiteralType"]);
});

for (const [why, negative] of [
  ["an unbalanced <", "relayCommand<Foo('unbalancedName');"],
  ["an unbalanced nested <", "liveRelayRead<Array<Foo>('unbalancedNested', {});"],
  ["a closer that does not match its opener", "relayCommand<Foo)('mismatchedCloser');"],
  ["an arrow's > as the only closer", "liveRelayRead<(x: A) =>('arrowOnlyCloser');"],
  ["an indexed access, not a call", "const t = relayCommand<Foo>['notACall'];"],
  ["a different callee", "relayCommandLike<Foo<Bar>>('otherCallee');"],
  ["a first argument that is not a literal", "relayCommand<Foo<Bar>>(name, 'secondArg');"],
]) {
  test(`(f) negative control: ${why} extracts nothing`, () => {
    // The real site after it is still read, so the scan recovered.
    const src = `${negative}\nrelayCommand('stillRead', {});`;
    assert.deepEqual(wrapperActions(src), ["stillRead"]);
  });
}

function routeFor(handler) {
  return extractRouteTable(SDK_SRC).find((r) => r.handler === handler);
}

test("route table rows: one per documented handler with a dispatch site", () => {
  const rows = extractRouteTable(SDK_SRC);
  assert.deepEqual(rows.map((r) => r.handler).sort(), [
    "handle_by_id",
    "handle_crate_visible",
    "handle_legacy",
    "handle_long_doc",
    "handle_plain",
    "handle_public",
    "handle_typed",
  ]);
});

test("(a) route table pairs _typed and _by_id handlers with their action", () => {
  assert.deepEqual(routeFor("handle_typed"), {
    method: "POST",
    path: "/ui-bridge/sdk/typed",
    desc: "(a) the _typed entry point",
    handler: "handle_typed",
    action: "typedAction",
  });
  assert.equal(routeFor("handle_by_id")?.action, "byIdAction");
  assert.equal(routeFor("handle_by_id")?.path, "/ui-bridge/sdk/by-id/:app_id");
});

test("(b) pub(crate) and pub handlers are in the route table", () => {
  assert.equal(routeFor("handle_crate_visible")?.action, "crateVisibleAction");
  assert.equal(routeFor("handle_crate_visible")?.method, "DELETE");
  assert.equal(routeFor("handle_public")?.action, "publicAction");
});

test("(c) a route line followed by more doc lines keeps only the first as desc", () => {
  const row = routeFor("handle_long_doc");
  assert.equal(row?.action, "longDocAction");
  assert.equal(row?.method, "PATCH");
  assert.equal(row?.desc, "(c) route line followed by more doc lines");
});

test("a handler with no dispatch site does not borrow the next handler's", () => {
  // handle_ipc_only is followed by a `pub(crate) async fn` whose body has a
  // dispatch site; the body scan must stop at that signature.
  assert.equal(routeFor("handle_ipc_only"), undefined);
  assert.ok(!extractRouteTable(SDK_SRC).some((r) => r.action === "undocumentedAction"));
});

test("(e) a handler with several dispatch arms yields one row per distinct action", () => {
  // Shape of handle_element_state since runner 734ee33a1: the projection arm
  // dispatches first, the default arm second, and an arm may repeat an action.
  // Pairing only the FIRST dispatch site dropped the default arm's action.
  const src = `
/// GET /ui-bridge/sdk/two-arm/:id — (e) projection arm then default arm
async fn handle_two_arm(State(state): State<Arc<ApiState>>) -> impl IntoResponse {
    if projection.is_some() {
        dispatch_app_request_typed(
            &state,
            "secondArmAction",
            json!({}),
            Method::GET,
            "/two-arm",
            None,
        )
        .await
    } else if fallback {
        dispatch_app_request(&state, "secondArmAction", json!({}), Method::GET, "/two-arm", None).await
    } else {
        dispatch_app_request_typed(
            &state,
            "firstArmAction",
            json!({}),
            Method::GET,
            "/two-arm",
            None,
        )
        .await
    }
}

async fn handle_after(State(state): State<Arc<ApiState>>) -> impl IntoResponse {
    dispatch_app_request(&state, "afterAction", json!({}), Method::GET, "/after", None).await
}
`;
  const rows = extractRouteTable(src);
  assert.deepEqual(
    rows.map((r) => [r.action, r.handler, `${r.method} ${r.path}`]),
    [
      ["firstArmAction", "handle_two_arm", "GET /ui-bridge/sdk/two-arm/:id"],
      ["secondArmAction", "handle_two_arm", "GET /ui-bridge/sdk/two-arm/:id"],
    ],
  );
  assert.ok(rows.every((r) => r.desc === "(e) projection arm then default arm"));
});

test("doc header names the workspace-relative regenerate path", () => {
  const section = buildDocSection(extractRouteTable(SDK_SRC));
  assert.match(section, /_7 routes; /);
  assert.match(section, /--emit-doc ui-bridge\/docs-site\/docs\/wrappers\/action-vocabulary\.md/);
  assert.doesNotMatch(section, /--emit-doc docs-site\//);
});

// ---------------------------------------------------------------------------
// CLI: the script reads sdk_client.rs from its own checkout (<script>/..) and
// relay-handlers.ts from the ui-bridge sibling beside that checkout
// (<script>/../../ui-bridge), so copy it into a throwaway workspace with the
// fixtures at those paths. The checkout is deliberately NOT named
// `qontinui-runner`: CI checks the runner out under that name, and a script
// that assumed it would pass here too.
// ---------------------------------------------------------------------------

const CHECKOUT = "runner-checkout";

function makeWorkspace(relaySrc) {
  const root = mkdtempSync(join(tmpdir(), "validate-ws-actions-"));
  const scriptDir = join(root, CHECKOUT, "scripts");
  const sdkDir = join(root, CHECKOUT, "src-tauri", "src", "mcp");
  const relayDir = join(root, "ui-bridge", "packages", "ui-bridge", "src", "server");
  const docDir = join(root, "ui-bridge", "docs-site", "docs", "wrappers");
  for (const d of [scriptDir, sdkDir, relayDir, docDir]) mkdirSync(d, { recursive: true });
  copyFileSync(SCRIPT, join(scriptDir, "validate-ws-actions.mjs"));
  writeFileSync(join(sdkDir, "sdk_client.rs"), SDK_SRC);
  writeFileSync(join(relayDir, "relay-handlers.ts"), relaySrc);
  writeFileSync(join(docDir, "action-vocabulary.md"), "# Action Vocabulary\n");
  return root;
}

function runCli(root, ...args) {
  return spawnSync(
    process.execPath,
    [join(root, CHECKOUT, "scripts", "validate-ws-actions.mjs"), ...args],
    { encoding: "utf8" },
  );
}

test("CLI: full wrapper coverage passes and counts every runner site", () => {
  const root = makeWorkspace(RELAY_SRC);
  try {
    const r = runCli(root);
    assert.equal(r.status, 0, r.stderr);
    assert.match(r.stdout, /runner sites=8, wrapper actions=9, missing=0, orphans=1/);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("(d) CLI: a wrapper missing a _typed/_by_id action fails the check", () => {
  const relay = RELAY_SRC.split("\n")
    .filter((l) => !l.includes("'typedAction'") && !l.includes("'byIdAction'"))
    .join("\n");
  const root = makeWorkspace(relay);
  try {
    const r = runCli(root);
    assert.equal(r.status, 1, r.stdout);
    assert.match(r.stdout, /missing=2/);
    assert.match(r.stderr, /- byIdAction\n\s+- typedAction/);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("CLI: --emit-doc then --check-doc round-trips on the workspace-relative path", () => {
  const root = makeWorkspace(RELAY_SRC);
  const doc = "ui-bridge/docs-site/docs/wrappers/action-vocabulary.md";
  try {
    const emit = runCli(root, "--emit-doc", doc);
    assert.equal(emit.status, 0, emit.stderr);
    assert.match(emit.stdout, /wrote: .* \(7 routes\)/);
    const check = runCli(root, "--check-doc", doc);
    assert.equal(check.status, 0, check.stderr);
    const written = readFileSync(join(root, doc), "utf8");
    assert.match(written, /\| `crateVisibleAction` \| `DELETE \/ui-bridge\/sdk\/crate-visible`/);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});
