#!/usr/bin/env node
// Cross-language action-name validator + action-vocabulary doc generator.
//
// The runner's `dispatch_app_request(state, "<action>", ...)` call sites in
// sdk_client.rs — and its siblings `dispatch_app_request_typed(state,
// "<action>", ...)`, `dispatch_app_request_by_id(state, app_id, "<action>",
// ...)` and legacy `try_ws_dispatch(state, "<action>", payload)` — send
// `<action>` as the WS frame's action field. The wrapper SDK's
// HandlerRegistry dispatches each frame to the handler keyed by that string
// verbatim — a typo or rename on either side fails silently with NO_HANDLER
// at runtime.
//
// Default mode: extract every action name from both files and report any
// runner-side action that has no matching handler in the wrapper SDK's
// relay-handlers.ts vocabulary. Exits non-zero on drift.
//
// --emit-doc <path>: build a markdown action-vocabulary table from sdk_client.rs
//   (every handler with `/// METHOD /path — desc\n[pub[(crate)] ]async fn
//    handle_X(...)` and a dispatch site) and write it to <path>. <path>
//   resolves against the WORKSPACE root (the directory holding the
//   qontinui-runner and ui-bridge checkouts), so the ui-bridge doc is
//   `ui-bridge/docs-site/docs/wrappers/action-vocabulary.md` — see the
//   `vocab:gen` / `vocab:check` npm scripts.
//
// --check-doc <path>: compare what --emit-doc would write to the file at
//   <path>; exit non-zero if they differ. Same shape as `npm run graphql:check`.

import { readFileSync, realpathSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const __filename = fileURLToPath(import.meta.url);
const __dirname = dirname(__filename);
// This checkout, whatever its directory is named, and the directory holding
// it, where the ui-bridge sibling is checked out (`$GITHUB_WORKSPACE/..` in CI).
const runnerRoot = resolve(__dirname, "..");
const repoRoot = resolve(runnerRoot, "..");

const sdkClientPath = resolve(
  runnerRoot,
  "src-tauri",
  "src",
  "mcp",
  "sdk_client.rs",
);
const relayHandlersPath = resolve(
  repoRoot,
  "ui-bridge",
  "packages",
  "ui-bridge",
  "src",
  "server",
  "relay-handlers.ts",
);

function readFile(path) {
  try {
    return readFileSync(path, "utf8");
  } catch (err) {
    console.error(`fatal: cannot read ${path}: ${err.message}`);
    process.exit(2);
  }
}

// Match every dispatch entry point that carries a literal action name
// (including the strict action-envelope twins
// dispatch_app_request_action[_typed]):
//   dispatch_app_request(&state, "<name>", ...
//   dispatch_app_request_typed(&state, "<name>", ...
//   dispatch_app_request_by_id(&state, <app_id>, "<name>", ...
//   try_ws_dispatch(&state, "<name>", ...
// `\s*` between tokens crosses newlines, so multi-line call shapes like
//   dispatch_app_request(
//       &state,
//       "<name>",
//       ...
//   )
// are matched too. The action string is a "double-quoted" literal: the second
// argument, or the third for the `_by_id` form (whose second is the app id).
//
// DISPATCH_SITE is shared with `extractRouteTable` so the two can never again
// disagree about which entry points count. Its one capture group is the
// action name.
const DISPATCH_SITE =
  String.raw`\b(?:(?:dispatch_app_request(?:_action)?(?:_typed)?|try_ws_dispatch)\(\s*&state,\s*` +
  String.raw`|dispatch_app_request_by_id(?:_typed)?\(\s*&state,\s*&?[A-Za-z_][A-Za-z0-9_.]*,\s*)` +
  String.raw`"([^"]+)"`;

export function extractRunnerActions(src) {
  const out = new Set();
  for (const m of src.matchAll(new RegExp(DISPATCH_SITE, "g"))) out.add(m[1]);
  return out;
}

// Match the wrapper-SDK relay vocabulary. Five call shapes coexist in
// relay-handlers.ts:
//   relayCommand('<name>'[, ...])
//   relayCommandNamingTab('<name>', ...)  (relayCommand, with the answer naming
//     the tab it came from; ui-bridge e17b0a85)
//   relay.queueCommand<...>('<name>'[, ...])
//   relayWithFallback('<name>'[, ...])
//   liveRelayRead<...>('<name>'[, ...])  (reads routed like relayCommand,
//     answered by `liveRead`; ui-bridge 39409c71)
//
// Each callee is followed directly by `(` or by a type-argument list, and the
// type arguments may nest to any depth and span lines:
//   relayCommand<NonNullable<StateSummary['idleSignals']>>('getIdleStatus', …)
//   relayCommand<{
//     observedState: { state: Record<string, unknown> | null } | null;
//   }>('expectElement', …)
// A `<[^>]*>` pattern stops at the first `>`, so it missed both of those (real
// sites in relay-handlers.ts). Only expectElement dropped out of the
// vocabulary: getIdleStatus is also called plainly there, which hid the miss.
// `skipTypeArguments` walks the list instead. Whitespace is admitted between the list's `>` and the `(`.
const WRAPPER_CALLEE =
  /(?:\b(?:relayCommand(?:NamingTab)?|liveRelayRead|relayWithFallback)|\.queueCommand)(?=[<(])/g;
const WRAPPER_ACTION_ARG = /\s*\(\s*['"]([A-Za-z0-9_]+)['"]/y;

export function extractWrapperActions(src) {
  const out = new Set();
  for (const m of src.matchAll(WRAPPER_CALLEE)) {
    let at = m.index + m[0].length;
    if (src[at] === "<") {
      at = skipTypeArguments(src, at);
      if (at < 0) continue;
    }
    WRAPPER_ACTION_ARG.lastIndex = at;
    const arg = WRAPPER_ACTION_ARG.exec(src);
    if (arg) out.add(arg[1]);
  }
  return out;
}

const OPENER_OF = new Map([
  [">", "<"],
  [")", "("],
  ["]", "["],
  ["}", "{"],
]);

// `src[start]` is the `<` that opens a type-argument list. Return the index
// just past the `>` that closes it, or -1 when the `<` opens no balanced list
// (a comparison, or an unbalanced fragment). Every bracket kind is tracked, so
// a closer that does not match the innermost opener ends the scan as -1, and
// so does a `;` anywhere but inside an object type's `{ … }`, which is where a
// statement would end. `=>` is an arrow: its `>` closes nothing. String
// literals (a type may be `'a>b'`) and comments are skipped whole. Not handled:
// a template literal type whose `${…}` holds another backtick.
function skipTypeArguments(src, start) {
  const open = [];
  let i = start;
  while (i < src.length) {
    const c = src[i];
    if (c === "'" || c === '"' || c === "`") {
      i = skipQuoted(src, i);
      if (i < 0) return -1;
      continue;
    }
    if (c === "/" && src[i + 1] === "/") {
      const eol = src.indexOf("\n", i);
      if (eol < 0) return -1;
      i = eol + 1;
      continue;
    }
    if (c === "/" && src[i + 1] === "*") {
      const end = src.indexOf("*/", i + 2);
      if (end < 0) return -1;
      i = end + 2;
      continue;
    }
    if (c === "=" && src[i + 1] === ">") {
      i += 2;
      continue;
    }
    if (c === "<" || c === "(" || c === "[" || c === "{") {
      open.push(c);
    } else if (OPENER_OF.has(c)) {
      if (open.pop() !== OPENER_OF.get(c)) return -1;
      if (open.length === 0) return i + 1;
    } else if (c === ";" && open[open.length - 1] !== "{") {
      return -1;
    }
    i++;
  }
  return -1;
}

// `src[start]` opens a string literal; return the index just past its close,
// or -1 if it never closes (a '…' or "…" literal also ends at a newline).
function skipQuoted(src, start) {
  const quote = src[start];
  for (let i = start + 1; i < src.length; i++) {
    if (src[i] === "\\") {
      i++;
    } else if (src[i] === quote) {
      return i + 1;
    } else if (src[i] === "\n" && quote !== "`") {
      return -1;
    }
  }
  return -1;
}

// Build an (action, method, path, handler, description) table from
// sdk_client.rs. Each retrofitted handler has the shape
//
//   /// METHOD /path — description
//   /// (optional further doc lines)
//   [pub |pub(crate) ]async fn handle_X(...) -> ... {
//       ...
//       dispatch_app_request(&state, "<action>", ...)
//   }
//
// We pair each `/// METHOD /path — desc` doc line and the `async fn handle_X`
// signature it documents with EVERY dispatch site inside the handler body —
// any of the entry points `extractRunnerActions` matches — and emit one row
// per DISTINCT action. A handler with several arms (e.g. handle_element_state,
// whose projection arm dispatches getElementState before its default arm's
// getElementReactState) yields one row per action it can dispatch; pairing
// with only the first site dropped the later arms' actions from the doc.
// Handlers without a dispatch site (e.g. IPC-only handlers) are skipped
// intentionally — they don't belong in the action vocabulary table.
export function extractRouteTable(src) {
  // `(?:\/\/\/[^\n]*\n)*` admits further `///` lines between the route line
  // and the signature; `VIS` admits `pub ` / `pub(crate) ` in front of
  // `async fn`. The body runs from the signature to whichever comes first:
  // the handler's column-0 closing `\n}`, or the next column-0 item start
  // (`fn`, `async fn`, `mod`, `impl`, `#[`, `///`). So a handler whose close
  // is not at column 0 is still scanned, bounded by the next item, rather
  // than dropped. A column-0 `}` inside a multi-line string literal would end
  // the body early (none occur in sdk_client.rs today).
  //
  // Not admitted (none occur in sdk_client.rs today; a handler using one is
  // silently left out of the table): `pub(in path)` visibility, a `#[...]`
  // attribute between the doc comment and the signature, and a handler
  // indented inside an `impl`/`mod` (the header must start at column 0).
  const VIS = String.raw`(?:pub(?:\([a-z]+\))? )?`;
  const re = new RegExp(
    String.raw`\/\/\/\s+(GET|POST|PUT|DELETE|PATCH)\s+(\S+)(?:\s+—\s+([^\n]+))?\n` +
      String.raw`(?:\/\/\/[^\n]*\n)*` +
      String.raw`${VIS}async fn (handle_[a-z0-9_]+)\b`,
    "g",
  );
  const nextItem = new RegExp(String.raw`\n(?:${VIS}(?:async fn |fn |mod |impl\b)|#\[|\/\/\/)`);
  const site = new RegExp(DISPATCH_SITE, "g");
  const rows = [];
  for (const m of src.matchAll(re)) {
    const rest = src.slice(m.index + m[0].length);
    const ends = [rest.indexOf("\n}"), rest.search(nextItem)].filter((i) => i >= 0);
    const body = ends.length ? rest.slice(0, Math.min(...ends)) : rest;
    const actions = new Set();
    for (const d of body.matchAll(site)) actions.add(d[1]);
    for (const action of actions) {
      rows.push({
        method: m[1],
        path: m[2],
        desc: (m[3] ?? "").trim(),
        handler: m[4],
        action,
      });
    }
  }
  // Sort by action, then path, for stable output.
  rows.sort((a, b) => a.action.localeCompare(b.action) || a.path.localeCompare(b.path));
  return rows;
}

function renderRouteTable(rows) {
  const lines = [];
  lines.push("| Action | HTTP route | Handler |");
  lines.push("| --- | --- | --- |");
  for (const r of rows) {
    const desc = r.desc ? ` — ${r.desc}` : "";
    lines.push(`| \`${r.action}\` | \`${r.method} ${r.path}\`${desc} | \`${r.handler}\` |`);
  }
  return lines.join("\n") + "\n";
}

// `--emit-doc <path>` and `--check-doc <path>` are doc-generation modes that
// produce a deterministic markdown table extracted from sdk_client.rs. The
// table is wrapped in HTML comment markers so action-vocabulary.md can have
// hand-written prose around it, and the doc-check pattern (similar to
// `npm run graphql:check`) catches drift in CI.
const BEGIN = "<!-- BEGIN auto-generated by scripts/validate-ws-actions.mjs -->";
const END = "<!-- END auto-generated -->";

export function buildDocSection(rows) {
  // `<!-- prettier-ignore -->` keeps the prettier hook from rewriting the
  // generated table with column padding — otherwise --check-doc would always
  // fail post-commit because the on-disk shape (padded) wouldn't match what
  // --emit-doc writes (unpadded).
  //
  // The regenerate command names the path the way the script resolves it —
  // against the workspace root, so `ui-bridge/...` — and is run from the
  // qontinui-runner checkout (it is that repo's `vocab:gen` npm script).
  const header = `${BEGIN}\n\n_${rows.length} routes; regenerate from a qontinui-runner checkout (with ui-bridge beside it) via \`npm run vocab:gen\`, i.e. \`node scripts/validate-ws-actions.mjs --emit-doc ui-bridge/docs-site/docs/wrappers/action-vocabulary.md\`._\n\n<!-- prettier-ignore -->\n`;
  return `${header}${renderRouteTable(rows)}\n${END}`;
}

export function replaceAutoSection(existing, replacement) {
  const startIdx = existing.indexOf(BEGIN);
  const endIdx = existing.indexOf(END);
  if (startIdx === -1 || endIdx === -1 || endIdx < startIdx) {
    // No existing markers — append at the end of the file with a blank line.
    return existing.replace(/\s*$/, "\n\n") + replacement + "\n";
  }
  return existing.slice(0, startIdx) + replacement + existing.slice(endIdx + END.length);
}

function main() {
  const argEmit = process.argv.indexOf("--emit-doc");
  const argCheck = process.argv.indexOf("--check-doc");
  if (argEmit !== -1 || argCheck !== -1) {
    const idx = argEmit !== -1 ? argEmit : argCheck;
    const docPath = process.argv[idx + 1];
    if (!docPath) {
      console.error(`fatal: ${process.argv[idx]} requires a path argument (target markdown file)`);
      process.exit(2);
    }
    const rows = extractRouteTable(readFile(sdkClientPath));
    if (rows.length === 0) {
      console.error("fatal: no handler/dispatch pairs found in sdk_client.rs");
      process.exit(2);
    }
    const replacement = buildDocSection(rows);
    const targetPath = resolve(repoRoot, docPath);
    let existing;
    try {
      existing = readFileSync(targetPath, "utf8");
    } catch (err) {
      console.error(`fatal: cannot read ${targetPath}: ${err.message}`);
      process.exit(2);
    }
    const next = replaceAutoSection(existing, replacement);
    if (argEmit !== -1) {
      if (next === existing) {
        console.log(`ok: ${docPath} already up to date (${rows.length} routes)`);
      } else {
        writeFileSync(targetPath, next);
        console.log(`wrote: ${docPath} (${rows.length} routes)`);
      }
      process.exit(0);
    }
    // --check-doc
    if (next !== existing) {
      console.error(
        `ERROR: ${docPath} is stale — re-run \`npm run validate:ws-actions -- --emit-doc ${docPath}\` and commit the result`,
      );
      process.exit(1);
    }
    console.log(`ok: ${docPath} matches generated content (${rows.length} routes)`);
    process.exit(0);
  }

  const runnerActions = extractRunnerActions(readFile(sdkClientPath));
  const wrapperActions = extractWrapperActions(readFile(relayHandlersPath));

  if (runnerActions.size === 0) {
    console.error(
      "fatal: no dispatch_app_request or try_ws_dispatch call sites found in sdk_client.rs",
    );
    process.exit(2);
  }
  if (wrapperActions.size === 0) {
    console.error("fatal: no relay-handler action names found in relay-handlers.ts");
    process.exit(2);
  }

  const missing = [...runnerActions].filter((a) => !wrapperActions.has(a)).sort();
  const orphans = [...wrapperActions].filter((a) => !runnerActions.has(a)).sort();

  console.log(
    `runner sites=${runnerActions.size}, wrapper actions=${wrapperActions.size}, ` +
      `missing=${missing.length}, orphans=${orphans.length}`,
  );

  if (missing.length > 0) {
    console.error("\nERROR: runner dispatches actions the wrapper SDK has no handler for:");
    for (const a of missing) console.error(`  - ${a}`);
    console.error("\nA WS-transport wrapper will fail with NO_HANDLER for these actions.");
    console.error(
      "Either add the handler in ui-bridge/packages/ui-bridge/src/server/relay-handlers.ts,",
    );
    console.error(
      "or change the runner-side action name in sdk_client.rs to match an existing handler.",
    );
    process.exit(1);
  }

  // Orphans are informational only — a wrapper-SDK action with no runner caller
  // just means the runner doesn't proxy that surface yet. Not an error.
  if (process.argv.includes("--verbose") && orphans.length > 0) {
    console.log("\nwrapper actions with no runner caller (informational):");
    for (const a of orphans) console.log(`  - ${a}`);
  }

  console.log("ok: every runner action has a matching wrapper handler");
}

// Run only when invoked as a script, so scripts/__tests__ can import the
// extractors without the CLI reading the sibling checkouts or exiting.
if (process.argv[1] && import.meta.url === pathToFileURL(realpathSync(process.argv[1])).href) {
  main();
}
