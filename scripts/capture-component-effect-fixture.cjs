#!/usr/bin/env node
// Component-action `effect` boundary fixture capture.
//
// Plan 2026-09-04-effect-calculus-joins-the-component-action-registry, Phase 1.
//
// WHY THIS EXISTS
// ---------------
// The coarse `effect` annotation (`'read' | 'write' | 'destructive'`) is
// declared by an app author on a `ComponentActionDef` in the SDK, and read on
// the Rust side as `qontinui_types::ui_bridge::ComponentActionInfo::effect`.
// Both halves compiled fine for weeks while the value did NOT cross the
// boundary: the runner's `serializeComponent` per-action projection is a CLOSED
// list of explicit picks with no spread, so an unlisted field is silently
// dropped on the way out. The Rust type declaring the field is therefore NOT
// evidence that any value ever reaches it.
//
// This script captures the component list of the `/control/components`
// response body the runner would emit for the registrations `FIXTURE_SOURCES`
// names, by:
//
//   1. parsing the REAL `useUIComponent({...})` registrations out of the files
//      `FIXTURE_SOURCES` names (TS AST — no hand-typed mirror of the
//      annotations), then
//   2. running the REAL `serializeComponent` from
//      `src/hooks/ui-bridge-events/utils.ts` over them (transpiled in-process,
//      so the allow-list under test is the shipped one), then
//   3. wrapping the result in the `{success, data:{components}}` part of the
//      envelope `ui_bridge_get_components_handler` emits (see
//      `src-tauri/src/mcp/ui_bridge/elements.rs`, `components_envelope`). The
//      envelope's other field, `data.wrapperComponents` (whether the
//      WebSocket-registered apps were asked), is left out: Rust sets it, not
//      the serializer under test, and `components_envelope_tests` pins it.
//
// The captured body is committed at
// `crates/runner-repo-tests/tests/fixtures/control-components-effect.json` and deserialized by
// `crates/runner-repo-tests/tests/repo_lints/component_effect_fixture.rs` into
// `Vec<qontinui_types::ui_bridge::UIBridgeComponent>`. So the pair spans the
// whole seam: SDK annotation -> runner serializer -> Rust type.
//
// Deleting the annotation in Settings.tsx, or the `effect:` line from
// `serializeComponent`, turns this script's verify mode red immediately and the
// Rust test red as soon as the fixture is regenerated. That is the point: the
// checks were mutation-tested against exactly those two deletions.
//
// Usage:
//   node scripts/capture-component-effect-fixture.cjs            # verify (CI)
//   node scripts/capture-component-effect-fixture.cjs --update   # regenerate
//
// Exit codes: 0 = fixture matches (or was written), 1 = drift / capture failure.

"use strict";

const fs = require("node:fs");
const path = require("node:path");
const ts = require("typescript");

const REPO_ROOT = path.resolve(__dirname, "..");
const UTILS_TS = path.join(REPO_ROOT, "src/hooks/ui-bridge-events/utils.ts");
const FIXTURE = path.join(REPO_ROOT, "crates/runner-repo-tests/tests/fixtures/control-components-effect.json");

const UPDATE = process.argv.includes("--update");

/**
 * The registrations captured into the fixture, in emission order.
 *
 * Phase 1 captured `settings-panel` alone, which carries `read` and `write`.
 * Phase 2 adds `zone-profile-picker` for one reason: it is the only way
 * `destructive` — the value the whole annotation exists for — actually crosses
 * the SDK -> serializer -> Rust seam in a committed artifact. A fixture that
 * only ever carries the two safe values leaves the deserialization of the
 * third unproven, and `IrEffect::Destructive` is precisely the variant a
 * consumer must never silently drop.
 *
 * This is a BOUNDARY fixture, not a coverage device: it is not trying to hold
 * all 60 annotated actions. Enumerated coverage over the whole corpus is
 * `src/lib/ui-bridge/action-effect-coverage.test.ts`; this pair proves the
 * wire carries what the source declares, for every value it can take.
 */
const FIXTURE_SOURCES = [
  {
    componentId: "settings-panel",
    file: path.join(REPO_ROOT, "src/components/settings/Settings.tsx"),
  },
  {
    componentId: "zone-profile-picker",
    file: path.join(REPO_ROOT, "src/components/terminal/ZoneProfilePicker.tsx"),
  },
];

/**
 * The annotations this capture exists to carry, used ONLY to make a drift
 * message diagnostic.
 *
 * These are deliberately NOT asserted here. The layering is: this script
 * CAPTURES faithfully and reports drift; `crates/runner-repo-tests/tests/
 * repo_lints/component_effect_fixture.rs` ASSERTS. Asserting in both places would mean a
 * deleted annotation could never be carried through to the Rust test at all —
 * the capture would refuse to regenerate — and a check whose failure mode
 * cannot be reached is a check nobody can mutation-test.
 */
const EXPECTED_EFFECTS = {
  "settings-panel": { save: "write", reset: "write", "switch-tab": "write", "list-tabs": "read" },
  "zone-profile-picker": {
    "load-profile": "destructive",
    "save-profile": "destructive",
    "delete-profile": "destructive",
    "list-profiles": "read",
  },
};

/**
 * Frozen so the capture is deterministic — `registeredAt` is a wall clock on a
 * live runner, and a moving value would make every re-capture look like drift.
 */
const FROZEN_REGISTERED_AT = 1_756_944_000_000; // 2026-09-04T00:00:00Z

function fail(message) {
  console.error(`ERROR: ${message}`);
  process.exit(1);
}

// --- 1. Statically evaluate the pieces of an object literal we can ----------

const UNRESOLVED = Symbol("unresolved");

/**
 * Top-level `const NAME = <initializer>` bindings of the source file being
 * captured, keyed by name.
 *
 * An action's `paramSchema` is legitimately HOISTED to a module constant when
 * its guarded handler binds against the same declaration
 * (`paramSchema: PROFILE_NAME_SCHEMA`, `handler: guardedHandler("…",
 * PROFILE_NAME_SCHEMA, run)` — see `src/lib/ui-bridge/guardedHandler.ts`).
 * Resolving only a same-file, top-level `const` keeps the capture a reading of
 * the source rather than an evaluation of it: no import is followed, nothing
 * is executed, and a `let`, a parameter, or a binding in another module still
 * comes back UNRESOLVED.
 */
let constBindings = new Map();

function collectConstBindings(sf) {
  const map = new Map();
  for (const stmt of sf.statements) {
    if (!ts.isVariableStatement(stmt)) continue;
    if ((stmt.declarationList.flags & ts.NodeFlags.Const) === 0) continue;
    for (const decl of stmt.declarationList.declarations) {
      if (ts.isIdentifier(decl.name) && decl.initializer) map.set(decl.name.text, decl.initializer);
    }
  }
  return map;
}

/**
 * Evaluate the subset of expressions an action declaration legitimately uses:
 * literals, `+`-concatenated string literals (the `list-tabs` description is
 * written that way), object literals, array literals, and an identifier bound
 * by a same-file top-level `const` (see {@link collectConstBindings}).
 * Anything else — a handler, a call, any other identifier — comes back
 * UNRESOLVED and is dropped by the caller rather than guessed at.
 */
function evalStatic(node, resolving = new Set()) {
  if (!node) return UNRESOLVED;
  if (ts.isIdentifier(node)) {
    const init = constBindings.get(node.text);
    if (!init || resolving.has(node.text)) return UNRESOLVED;
    return evalStatic(init, new Set([...resolving, node.text]));
  }
  if (ts.isStringLiteral(node) || ts.isNoSubstitutionTemplateLiteral(node)) return node.text;
  if (ts.isNumericLiteral(node)) return Number(node.text);
  if (node.kind === ts.SyntaxKind.TrueKeyword) return true;
  if (node.kind === ts.SyntaxKind.FalseKeyword) return false;
  if (node.kind === ts.SyntaxKind.NullKeyword) return null;
  if (ts.isParenthesizedExpression(node)) return evalStatic(node.expression, resolving);
  if (ts.isAsExpression(node) || ts.isSatisfiesExpression(node))
    return evalStatic(node.expression, resolving);
  if (ts.isBinaryExpression(node) && node.operatorToken.kind === ts.SyntaxKind.PlusToken) {
    const left = evalStatic(node.left, resolving);
    const right = evalStatic(node.right, resolving);
    if (typeof left === "string" && typeof right === "string") return left + right;
    return UNRESOLVED;
  }
  if (ts.isArrayLiteralExpression(node)) {
    const out = [];
    for (const el of node.elements) {
      const v = evalStatic(el, resolving);
      if (v === UNRESOLVED) return UNRESOLVED;
      out.push(v);
    }
    return out;
  }
  if (ts.isObjectLiteralExpression(node)) {
    const out = {};
    for (const prop of node.properties) {
      if (!ts.isPropertyAssignment(prop)) continue;
      const key = propertyName(prop.name);
      if (key === null) continue;
      const v = evalStatic(prop.initializer, resolving);
      if (v === UNRESOLVED) continue;
      out[key] = v;
    }
    return out;
  }
  return UNRESOLVED;
}

function propertyName(name) {
  if (ts.isIdentifier(name)) return name.text;
  if (ts.isStringLiteral(name)) return name.text;
  return null;
}

function objectProperty(objectLiteral, key) {
  const prop = objectLiteral.properties.find(
    (p) => ts.isPropertyAssignment(p) && propertyName(p.name) === key,
  );
  return prop ? prop.initializer : null;
}

// --- 2. Pull the fixture component's registration out of Settings.tsx -------

/** Fields of a `ComponentActionDef` that are DATA (a handler is not). */
const ACTION_FIELDS = ["id", "label", "description", "paramSchema", "effect"];

function readFixtureRegistration({ componentId: FIXTURE_COMPONENT_ID, file: SOURCE_FILE }) {
  const src = fs.readFileSync(SOURCE_FILE, "utf8");
  const sf = ts.createSourceFile(SOURCE_FILE, src, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
  constBindings = collectConstBindings(sf);

  let found = null;
  const visit = (node) => {
    if (
      ts.isCallExpression(node) &&
      ts.isIdentifier(node.expression) &&
      node.expression.text === "useUIComponent" &&
      node.arguments.length >= 1 &&
      ts.isObjectLiteralExpression(node.arguments[0])
    ) {
      const arg = node.arguments[0];
      const id = evalStatic(objectProperty(arg, "id"));
      if (id === FIXTURE_COMPONENT_ID) found = arg;
    }
    ts.forEachChild(node, visit);
  };
  visit(sf);

  if (!found) {
    fail(
      `no \`useUIComponent({ id: "${FIXTURE_COMPONENT_ID}", ... })\` call found in ` +
        `${path.relative(REPO_ROOT, SOURCE_FILE)}. The effect boundary fixture is gone — ` +
        `re-point FIXTURE_SOURCES at components that are still registered, and update ` +
        `scripts/contract-smoke.ps1 Probe 2b + crates/runner-repo-tests/tests/repo_lints/component_effect_fixture.rs to match.`,
    );
  }

  const actionsNode = objectProperty(found, "actions");
  if (!actionsNode || !ts.isArrayLiteralExpression(actionsNode)) {
    fail(`\`${FIXTURE_COMPONENT_ID}\` has no array-literal \`actions\` property to capture.`);
  }

  const actions = [];
  for (const el of actionsNode.elements) {
    if (!ts.isObjectLiteralExpression(el)) {
      fail(
        `\`${FIXTURE_COMPONENT_ID}.actions\` contains a non-object-literal entry ` +
          `(spread/computed?). The capture needs plain literals — update this parser.`,
      );
    }
    const action = {};
    for (const field of ACTION_FIELDS) {
      const v = evalStatic(objectProperty(el, field));
      if (v !== UNRESOLVED && v !== undefined) action[field] = v;
    }
    if (typeof action.id !== "string") {
      fail(`an action of \`${FIXTURE_COMPONENT_ID}\` has no statically-readable string \`id\`.`);
    }
    actions.push(action);
  }

  const component = {
    id: FIXTURE_COMPONENT_ID,
    name: evalStatic(objectProperty(found, "name")),
    description: evalStatic(objectProperty(found, "description")),
    actions,
    // Not declared on the registration; the live registry fills these in.
    // Frozen here so re-capture is deterministic (see FROZEN_REGISTERED_AT).
    elementIds: [],
    registeredAt: FROZEN_REGISTERED_AT,
    mounted: true,
  };
  for (const key of ["name", "description"]) {
    if (component[key] === UNRESOLVED) delete component[key];
  }

  return component;
}

// --- 3. Load the REAL serializeComponent from utils.ts ----------------------

/**
 * `utils.ts` imports runtime modules that `serializeComponent` never
 * touches. Stubbing them keeps the capture free of a DOM/Tauri environment
 * while leaving the function under test untouched. An unexpected import throws
 * rather than resolving to an empty object — a new runtime dependency in this
 * module is something the capture must surface, not paper over.
 */
const MODULE_STUBS = {
  "@/lib/runner-api": { getApiPort: () => 0 },
  "@qontinui/ui-bridge": { serializeRegisteredElement: () => ({}) },
  "./types": {},
  "./windowClock": { askWindow: async () => {}, readWindowClock: () => ({}) },
};

function loadSerializeComponent() {
  const source = fs.readFileSync(UTILS_TS, "utf8");
  const { outputText } = ts.transpileModule(source, {
    compilerOptions: {
      module: ts.ModuleKind.CommonJS,
      target: ts.ScriptTarget.ES2022,
      esModuleInterop: true,
    },
    fileName: UTILS_TS,
  });

  const moduleObj = { exports: {} };
  const stubRequire = (specifier) => {
    if (Object.prototype.hasOwnProperty.call(MODULE_STUBS, specifier)) {
      return MODULE_STUBS[specifier];
    }
    throw new Error(
      `capture-component-effect-fixture: unexpected runtime import "${specifier}" in ` +
        `${path.relative(REPO_ROOT, UTILS_TS)}. Add a stub to MODULE_STUBS if ` +
        `serializeComponent does not depend on it.`,
    );
  };

  // eslint-disable-next-line no-new-func -- deliberate: the function under test
  // must be the shipped one, not a re-implementation.
  const factory = new Function(
    "exports",
    "require",
    "module",
    "__filename",
    "__dirname",
    outputText,
  );
  factory(moduleObj.exports, stubRequire, moduleObj, UTILS_TS, path.dirname(UTILS_TS));

  const fn = moduleObj.exports.serializeComponent;
  if (typeof fn !== "function") {
    fail(
      `serializeComponent is not exported from ${path.relative(REPO_ROOT, UTILS_TS)} — ` +
        `the capture cannot exercise the allow-list it is meant to guard.`,
    );
  }
  return fn;
}

// --- 4. Capture ------------------------------------------------------------

function capture() {
  const serializeComponent = loadSerializeComponent();
  const serialized = FIXTURE_SOURCES.map((source) =>
    serializeComponent(readFixtureRegistration(source)),
  );

  // JSON.stringify drops `undefined`-valued keys, which is exactly the
  // encoding an unclassified action must have: ABSENT, never a fabricated
  // default. Round-tripping here makes the committed fixture byte-identical to
  // what the IPC layer puts on the wire.
  const body = JSON.parse(
    JSON.stringify({
      success: true,
      data: { components: serialized },
    }),
  );

  return body;
}

/**
 * Turn a drift into an ACTIONABLE drift. A body that lost `effect` looks, in a
 * raw diff, like any other whitespace-ish change; naming the two places the
 * field is dropped from saves the reader the investigation that produced this
 * script in the first place.
 */
function effectDiagnostics(body) {
  const notes = [];
  for (const source of FIXTURE_SOURCES) {
    const component = body.data.components.find((c) => c.id === source.componentId);
    if (!component) {
      notes.push(`component \`${source.componentId}\` is not in the capture at all`);
      continue;
    }
    const expectations = EXPECTED_EFFECTS[source.componentId] ?? {};
    for (const [actionId, expected] of Object.entries(expectations)) {
      const action = component.actions.find((a) => a.id === actionId);
      if (!action) {
        notes.push(`action \`${source.componentId}.${actionId}\` is not in the capture at all`);
        continue;
      }
      if (action.effect === undefined) {
        notes.push(
          `\`${source.componentId}.${actionId}.effect\` is ABSENT from the capture (expected ` +
            `"${expected}"). Either the annotation was removed from ` +
            `${path.relative(REPO_ROOT, source.file)}, or \`effect: a.effect\` was removed from ` +
            `serializeComponent's CLOSED per-action allow-list in ` +
            `${path.relative(REPO_ROOT, UTILS_TS)} — see ` +
            `src-tauri/src/mcp/ui_bridge/CONTRACT.md, "serializeComponent field allow-list"`,
        );
      } else if (action.effect !== expected) {
        notes.push(
          `\`${source.componentId}.${actionId}.effect\` is "${action.effect}", was "${expected}"`,
        );
      }
    }
  }
  return notes;
}

const body = capture();
const rendered = JSON.stringify(body, null, 2) + "\n";

if (UPDATE) {
  fs.mkdirSync(path.dirname(FIXTURE), { recursive: true });
  fs.writeFileSync(FIXTURE, rendered);
  const summary = body.data.components
    .map((c) => `${c.id} (${c.actions.length} actions)`)
    .join(", ");
  console.log(
    `component-effect-fixture:update — wrote ${summary} to ${path.relative(REPO_ROOT, FIXTURE)}`,
  );
  process.exit(0);
}

if (!fs.existsSync(FIXTURE)) {
  fail(
    `${path.relative(REPO_ROOT, FIXTURE)} is missing. Run ` +
      `\`node scripts/capture-component-effect-fixture.cjs --update\` and commit it.`,
  );
}

const committed = fs.readFileSync(FIXTURE, "utf8");
if (committed !== rendered) {
  console.error("");
  console.error("ERROR: the captured /control/components body drifted from the committed fixture.");
  console.error("       Something changed in a captured registration or in serializeComponent's");
  console.error("       per-action allow-list. Confirm the change is intended, then run");
  console.error("       `node scripts/capture-component-effect-fixture.cjs --update` and commit.");
  for (const note of effectDiagnostics(body)) console.error(`   ! ${note}`);
  console.error("");
  console.error("--- committed ---");
  console.error(committed);
  console.error("--- captured ---");
  console.error(rendered);
  process.exit(1);
}

const carried = Object.values(EXPECTED_EFFECTS).reduce(
  (n, byAction) => n + Object.keys(byAction).length,
  0,
);
const distinct = new Set(
  Object.values(EXPECTED_EFFECTS).flatMap((byAction) => Object.values(byAction)),
);
console.log(
  `component-effect-fixture OK — ${FIXTURE_SOURCES.map((f) => `\`${f.componentId}\``).join(", ")} ` +
    `captured through the real serializeComponent match ` +
    `${path.relative(REPO_ROOT, FIXTURE)} (${carried} effect annotations carried, ` +
    `${distinct.size} of the 3 IREffect values represented)`,
);
