/**
 * Registers the Phase 1 terminal-page action set with the command
 * registry. One call per Terminal page mount; unregisters on unmount.
 *
 * Action coverage matches `./audit.md`'s top-10 collapsed to 10 registry
 * entries:
 *
 *   - `terminal.focus`       — `/focus <n|next|prev|needs-input>`
 *   - `terminal.spawn`       — `/spawn`
 *   - `terminal.spawn-ai`    — `/spawn-ai` (alias `/spawn-best`; `account`
 *                              accepts `"best"` per the Phase 1b decision
 *                              to collapse `create-best-account` into a
 *                              single registry entry — clean code over
 *                              two parallel handlers)
 *   - `terminal.spawn-with`  — `/spawn-with`
 *   - `terminal.approve-all` — `/approve-all`
 *   - `terminal.maximize`    — `/maximize [<n>]`
 *   - `terminal.close`       — `/close [<n>]`
 *   - `terminal.layout`      — `/layout <preset>`
 *   - `terminal.mode`        — `/terminal.mode [grid|tmux]` (alias `/work-mode`;
 *                              no argument toggles)
 *   - `terminal.restart`     — `/restart [<n>]`
 *   - `terminal.swap`        — `/swap <a> <b>`
 *
 * The existing `useUIComponent` registrations in `TerminalPage.tsx`,
 * `TerminalTabBar.tsx`, `ZoneLayoutPicker.tsx`, and
 * `ZoneProfilePicker.tsx` remain UNCHANGED in this commit. Phase 1c will
 * introduce the UI Bridge adapter that projects registry entries into
 * those component-level action ids; until then both surfaces coexist
 * and source from the same underlying functions (`onQuickLaunch`,
 * `onLaunchAiSession`, `zoneLayout.*`, `closeTerminal`,
 * `transitionEffects.handleRestartInZone`) so drift is structurally
 * prevented.
 *
 * See the design rationale in `plans/2026-05-28-terminal-page-redesign-plan.md`
 * §1 and the per-action keystroke budget in `./audit.md`.
 */

import { invoke } from "@tauri-apps/api/core";
import { instanceStorage } from "@/lib/instance-storage";
import { writeClipboard } from "@/lib/clipboard";

import {
  usePageSessionGetter,
  useTerminalSession,
  useTransitionEffects,
  useUIStateCx,
  useZoneMetadata,
} from "../contexts";
import type { AccountUsageInfo } from "../useSessionManager";
import { compareByUsageHeadroom } from "../../settings/types";
import type { ResultCardSpec, ResultCardSection } from "../result-card";
import { buildMetricsCardSpec, buildHistoryCardSpec } from "../result-card";
import { displayNameOf, getSessionLedgerReport, type LedgerEntry } from "@/lib/session-ledger";
import type { CommandResponse } from "../types";
import type { CloseRoute } from "../pendingCloseReducer";
import { personActsNow, type SpawnSource } from "../spawnSource";
import {
  computeAutoGrowLayoutId,
  FLOW_GRID_ID,
  LAYOUT_PRESETS,
  resolveLayoutArg,
} from "../useZoneLayout";
import type { CommandAction, CommandResult, ResolverContext } from "./types";
import { readTextArg, textArg } from "./parse";
import { useCommandAction } from "./useCommandAction";
import { getTerminalHotStore } from "../terminalHotStore";
import { requestSessionSearchOpen, sessionSearchPaletteStore } from "../sessionSearchPaletteStore";
import { MAXIMIZE_IN_TMUX_ERROR } from "../zone-grid/maximizeActions";
import { parseLayoutOriginArg, predictLayoutOrigin, reportLayoutOrigin } from "../zoneAutoTrim";
import { useOrchestrateCommand } from "./orchestrateCommand";
import { deriveVerdict, effect, fail, ok, stateEffect, type EffectReport } from "./verdict";
import { describeThrown } from "@/lib/utils";
import type { ApprovalReport } from "../approveAll";
import { REMOTE_RESTART_REFUSAL } from "../remoteParity";
import {
  WORK_MODE_NAMES,
  applyWorkModeRequest,
  parseWorkModeRequest,
  type WorkModeChange,
} from "../terminalWorkModeControl";
import { describeSkippedInferred, isNeedsInputState, partitionPermissionAsks } from "../agentTruth";

/**
 * Inputs that can't be read from the existing React contexts — handed in
 * by `TerminalPageInner` because the spawn closures it constructs hold
 * page-local state (layout picker, write-when-ready cadence) that we
 * don't want to duplicate here. Reading everything else (`tabs`,
 * `activeId`, `zoneLayout`, `closeTerminal`, `sessionStates`,
 * `terminalRefs`, `transitionEffects.handleRestartInZone`) directly from
 * the contexts keeps this hook trivially update-safe.
 */
export interface TerminalCommandsContext {
  /**
   * Spawn N plain PTY tabs and zone-assign them. Mirrors the closure at
   * `TerminalPage.tsx:539` (passed down as `onQuickLaunch` to
   * `TerminalTabBar`). Returns the new tab ids in creation order.
   */
  spawnPlain: (count: number, autoCommand?: string) => Promise<string[] | void>;
  /**
   * Spawn N AI sessions in a single account's `configDir`. Mirrors the
   * closure at `TerminalPage.tsx:559` (passed down as `onLaunchAiSession`
   * to `TerminalTabBar`).
   */
  spawnAi: (
    count: number,
    configDir: string,
    context?: string,
    /**
     * F3 — `/spawn-ai --tenant <slug|uuid>`. Omitted → the page's
     * spawn-tenant selection (F2) applies.
     */
    tenantId?: string,
    /** Whether a person gave the command: reading the tenant names takes a while. */
    options?: Pick<SpawnSource, "startedByPerson">,
  ) => Promise<string[] | void>;
  /**
   * Snapshot of the available Claude Code accounts, in the original
   * `useSessionManager` shape (NOT sorted). Handlers sort locally when
   * resolving `account: "best"`.
   */
  accounts: AccountUsageInfo[];
  /**
   * Tenant ids this device is bound to (`useTenant().candidates`). Used to
   * resolve `/spawn-ai --tenant <value>` — see `resolveTenantArg`. Empty on a
   * single-tenant / unpaired device, which makes any `--tenant` fail loudly
   * rather than bind to something the device has no credential for.
   */
  tenantCandidates: readonly string[];
  /**
   * Read the bound tenants' coord slugs (one coord round-trip), so
   * `--tenant` can take a name. Optional and called only when the value is not
   * an exact bound id; a rejection is treated as "names UNKNOWN" and the
   * resolver falls back to ids alone, saying so in its error.
   */
  tenantSlugs?: () => Promise<readonly TenantSlug[]>;
  /**
   * Deliver an approval keystroke to the named panes and report what
   * actually reached a PTY (`../approveAll.ts`).
   *
   * This closure exists because the handler could not observe its own effect.
   * `/approve-all` wrote through
   * `terminalRefs.current.get(id)?.current?.writeToTerminal("y\r")` and then
   * counted the tabs it had INTENDED to reach — two optional chains, neither
   * observed, on the most irreversible command on the page. The count is now
   * the number of write envelopes that said `success: true`, and the page
   * supplies a route that works for an unmounted pane instead of silently
   * skipping it.
   */
  approveAll: (tabIds: readonly string[], text: string) => Promise<ApprovalReport>;
  /**
   * Sort the zone-grid by session state — `needs-input` first, then
   * `error`, then the rest. Mirrors `useZoneActions.handleSortZones`,
   * which is the closure ZoneStatusBar's "Sort Zones" button used.
   * Threaded through here so the registry can fire it without
   * re-importing `useZoneActions`.
   *
   * Reports how many zone assignments the sort actually MOVED. A grid that is
   * already sorted moves nothing, and `/sort-zones` used to render `✓` for it
   * — a `() => void` closure cannot tell the two apart, which is why the
   * signature changed rather than the handler.
   */
  sortZones: () => { moved: number; total: number };
  /**
   * Export every session's transcript to file. Mirrors
   * `useZoneActions.handleExportOutput`, the closure ZoneStatusBar's
   * "Export" button used.
   *
   * Reports the number of sessions written, and whether the operator
   * DISMISSED the save dialog — which the void version rendered as `✓` for an
   * export that never happened.
   */
  exportAll: () => Promise<{ exported: number; cancelled: boolean; error?: string }>;
  /**
   * Open the DocFinder modal. Mirrors the closure ZoneStatusBar's
   * "Doc" button used (now lifted into `TerminalPage` so the modal
   * mount and the `/doc-finder` registry action share a single
   * `showDocFinder` state).
   *
   * `changed` is false when the modal was ALREADY open — the minimum signal
   * that distinguishes doing the thing from being in that state already.
   */
  openDocFinder: () => { changed: boolean };
  /**
   * Open the prompt-library modal (`/prompt`). Same lifted-state pattern
   * as `openDocFinder`: `TerminalPage` holds the `showPrompt` state so
   * the modal mount and this registry action share one source of truth.
   */
  openPromptModal: () => { changed: boolean };
  /**
   * Pop a result card. Threaded in from `TerminalPageInner` (which holds
   * the `ResultCardProvider`'s `showCard`). Used by `/metrics` and
   * `/history` to present the ZoneStatusBar popover bodies as a card.
   *
   * DELIBERATELY still `void`. `ResultCardContext.showCard` is a bare
   * `setState` into a provider this page does not own; making it return
   * `{shown: true}` would be a signal the closure invents about itself, which
   * is the assertion this phase is removing rather than a fix for it. The two
   * handlers that use it derive their verdict from the card SPEC they built
   * instead — a metrics card with no rows reports zero, which is the
   * observation that actually matters.
   */
  showCard: (spec: ResultCardSpec) => void;
}

/** `/copy-names` stand-in for a session with no resume line. */
const NO_RESUME_LINE = "no resume line — the account or the working directory is unknown";

/**
 * Every layout id `zoneLayout.setLayoutId` will actually accept — the
 * static preset table plus the synthesized past-9 flow grid, which is the
 * exact gate that function applies (`useZoneLayout.ts::setLayoutId`).
 * Derived rather than transcribed so `/layout` can never drift from the
 * presets: a hand-written list is what let `/layout bogus` report success
 * while `setLayoutId` silently dropped it on the floor.
 */
export const LAYOUT_IDS: readonly string[] = [
  ...LAYOUT_PRESETS.map((preset) => preset.id),
  FLOW_GRID_ID,
];

/**
 * `paramSchema` objects below follow the UI Bridge contract — loose
 * `Record<string, unknown>` with hint strings, no runtime validation.
 * The Phase 8 Tier-3 subprocess normalizes these into Anthropic-
 * compatible `input_schema` at spawn time. Keeping the shapes here as
 * data (not as TS literals) gives the future adapter exactly what it
 * needs to project them back into `useUIComponent` action defs.
 */
const SCHEMA = {
  focus: { target: 'number | "next" | "prev" | "needs-input"' },
  spawn: { count: "number (>= 1, defaults to 1)" },
  // Grammar: `/spawn-ai [<tenant>] [count] [account] [context]` — a first word
  // that is not a number is the tenant (`tenantFirstArgs`), so `/spawn-ai bau` works.
  spawnAi: {
    count: "number (>= 1, defaults to 1); a leading non-number is read as the TENANT name instead",
    account:
      'string — either a Claude account label (e.g. "gmail", "hotmail") or the literal "best" to pick the lowest-utilization account',
    context: "string (optional initial prompt auto-typed after `claude` starts)",
    // F3 — declared as a FLAG (leading `--`), so it is never bound
    // positionally and can sit anywhere on the line without shifting
    // `context`. See `parse.ts::FLAG_PREFIX`.
    "--tenant":
      "string (optional tenant — any unique part of its slug, or its id; may also be the first word: `/spawn-ai bau`; defaults to the device's default tenant for new sessions)",
  },
  spawnWith: {
    count: "number (>= 1, defaults to 1)",
    command: "string (shell command typed into each new terminal after spawn)",
  },
  empty: {},
  maximize: { zone: "number (1-based; defaults to the currently focused zone)" },
  close: {
    zone: "number (1-based zone index)",
    tabId: "string (explicit tab id; takes precedence over zone)",
  },
  layout: {
    preset: `string — one of ${LAYOUT_IDS.join(", ")}, or a window count (number >= 1)`,
    // Declared as a FLAG so it never shifts `preset`. Absent → the page the
    // operator is viewing; present → that page, which need not be on screen.
    "--page": "string (optional terminal page id; defaults to the active page)",
    // Who is choosing (`zoneAutoTrim.ts` `LayoutOrigin`). Absent → `operator`,
    // a layout auto-trim never shrinks. `auto` hands the page to the runner,
    // which then trims it when tabs close — what `/triage-sessions` sends when
    // it trims a page that predates the origin field (`legacy`).
    "--origin": 'string (optional; "operator" (default) or "auto")',
  },
  mode: { mode: `string (optional) — one of ${WORK_MODE_NAMES.join(", ")}; omitted toggles` },
  restart: { zone: "number (1-based; defaults to the currently focused zone)" },
  swap: { a: "number (1-based zone index)", b: "number (1-based zone index)" },
} as const;

/**
 * Turn a spawn closure's return into an HONEST verdict.
 *
 * `ctx.spawnPlain` / `ctx.spawnAi` resolve to the tab ids they actually
 * created, or to `void` when the page's spawn closure bailed before
 * creating anything (Tauri unavailable, PTY spawn refused, no account
 * resolved downstream). The old `ok(Array.isArray(result) ? result : [])`
 * therefore rendered `✓` for a `/spawn 2` that produced ZERO terminals —
 * the same false-success class as the `/generate` bug: a verdict derived
 * from "the call returned" rather than from what the call produced.
 *
 * The count is load-bearing, not just the emptiness: a partial spawn
 * (2 requested, 1 created) is a failure the operator has to see, because
 * the grid will not look like what they asked for.
 *
 * Exported so the contract is unit-testable without mounting the hook,
 * same split as `resolveZoneTarget` / `resolveTenantArg`.
 *
 * It is now a THIN ADAPTER over `deriveVerdict`, which generalizes the five
 * properties this function pioneered (see `verdict.ts`). The adaptation is
 * two things and nothing else:
 *
 *  - `what` is already PLURAL at all three call sites (`"terminals"`,
 *    `"AI sessions"`), so it is passed as both singular and plural rather
 *    than re-pluralised;
 *  - the success `value` stays the ID ARRAY, not an `EffectReport`. That is
 *    not stylistic: `TerminalPage.tsx` and `ZoneLayoutPicker.tsx` reach these
 *    three handlers through `callRegistry<string[]>("terminal.spawn", …)` and
 *    reshape the ids onto the UI Bridge wire (`{success, tab_ids,
 *    task_run_ids}`). Swapping the payload for a report would break external
 *    agents for a nicer status line, which is a bad trade — so `/spawn`
 *    renders the plain `✓` and the ids stay the contract.
 */
export function spawnVerdict(
  result: string[] | void,
  count: number,
  what: string = "terminals",
): CommandResult<string[]> {
  const ids = Array.isArray(result) ? result : [];
  const verdict = deriveVerdict({
    produced: ids,
    requested: count,
    verb: "spawned",
    noun: what,
    nounPlural: what,
    code: "spawn-failed",
  });
  return verdict.ok ? ok(ids) : verdict;
}

/**
 * Name WHY an approval did not land, from the write envelopes themselves.
 *
 * The codes are the ones `terminalWriteResult.ts` distinguishes because their
 * recoveries differ — `TERMINAL_EXITED` means restart the pane, and
 * `TERMINAL_WRITE_FAILED` means the pane is live and the IPC failed — so
 * collapsing them into "some failed" would throw away the only part of the
 * report the operator can act on.
 */
function describeUndelivered(report: ApprovalReport): string {
  const failed = report.deliveries.filter((d) => !d.delivered);
  if (failed.length === 0) return "";
  const byCode = new Map<string, number>();
  for (const d of failed) {
    const code = d.code ?? "unknown";
    byCode.set(code, (byCode.get(code) ?? 0) + 1);
  }
  return [...byCode].map(([code, n]) => `${n} ${code}`).join(", ");
}

/**
 * How many DATA ROWS a result card actually carries.
 *
 * `/metrics` and `/history` are the two commands whose only effect is showing
 * a card, and `ResultCardContext.showCard` is a bare `setState` that always
 * succeeds — so the closure has nothing honest to say about itself. What IS
 * observable is what went into the card: a metrics card built from a page
 * with no sessions has zero rows, and rendering that identically to a card
 * with forty is the same false-success shape as everything else in this
 * phase, one layer up.
 */
/**
 * How many things the card the handler just built actually shows.
 *
 * `sections` is only ONE of the two ways a card carries content, and summing
 * its rows was structurally always zero for the other. `/history`'s spec has
 * `title` / `subtitle` / `body` and no `sections` at all — the events are a
 * React body node — so `/history` rendered `noop · no events showed` over a
 * card whose own header read "EVENT HISTORY (47)". `/metrics` uses the same
 * helper and was truthful only because `buildMetricsCardSpec` happens to
 * populate `sections`.
 *
 * A body-bearing spec must now DECLARE its `itemCount` (the `ResultCardSpec`
 * union in `ResultCardContext.tsx` makes omitting it a compile error), so the
 * mismatch cannot recur silently for the next builder that renders its content
 * as a node.
 */
function countCardRows(spec: ResultCardSpec): number {
  if (spec.itemCount !== undefined) return spec.itemCount;
  return (spec.sections ?? []).reduce((n, section) => n + section.rows.length, 0);
}

/**
 * `/close`'s report for the one session it closed.
 *
 * The handler checks the id names an open tab before acting (`unknown-tab`,
 * `no-target`, `zone N has no session`), so by the time this is reached the
 * target has been OBSERVED to exist in `tabs`, and `affected: 1` is derived
 * from that observation rather than from the call having returned.
 *
 * `route` is what `closeTerminal` did. A `defer`red close has NOT killed the
 * PTY yet — it is killed when the 10 s Undo window expires — so it is reported
 * as pending ("closing", with the undo window in the detail) rather than as a
 * kill that has not happened. A Conductor worker's view is only HIDDEN (the
 * worker keeps running; the hidden-workers chip brings it back), so it is
 * reported as hidden, not closed.
 */
function closedOne(tabId: string, route: CloseRoute | undefined): EffectReport {
  if (route === "defer") {
    return effect("closing", "session", 1, { detail: `${tabId} (undo 10 s)` });
  }
  if (route === "hide-worker") {
    return effect("hid", "session", 1, { detail: `${tabId} (worker keeps running)` });
  }
  return effect("closed", "session", 1, { detail: tabId });
}

/**
 * Three-state read of a zone argument.
 *
 * The middle state is the whole point of the type. A field that was
 * SUPPLIED but doesn't parse (`/focus bogus`) must never be
 * indistinguishable from a field that was never supplied at all
 * (`/focus`) — collapsing the two to `null` is what made every
 * zone-taking command silently retarget the focused zone on a typo.
 */
export type ZoneArgRead =
  | { kind: "absent" }
  | { kind: "invalid"; raw: string }
  | { kind: "zone"; zone: number };

/**
 * Read a 1-based zone number out of an args bag. Accepts a literal
 * INTEGER or its string form; anything else that was actually supplied is
 * `invalid` rather than `absent`.
 *
 * A fractional zone is `invalid`, not floored — the same contract
 * {@link readCountArg} already had, and for the same reason it gives:
 * "rounding a count the operator did not write is a guess; naming the bad
 * token is not." This function used to `Math.floor` while claiming to be that
 * function's exact mirror, and the two answered differently for the same
 * token:
 *
 *     /close 4.9      →  ok, "closed 1 session — t4"   ← killed a PTY nobody named
 *     /maximize 2.9   →  ok, "maximized zone 2"
 *     /swap 1.9 3.2   →  ok, "moved 2 sessions"
 *     /spawn 2.7      →  error, "is not a count"       ← the mirror refused it
 *
 * `/close` is the one that makes this a correctness bug rather than a
 * consistency one: it is `destructive: true`, and flooring silently retargeted
 * an irreversible action onto a zone the operator did not write. A guess is not
 * allowed to pick which process dies.
 */
export function readZoneArg(args: Record<string, unknown>, field: string = "zone"): ZoneArgRead {
  const v = args[field];
  if (v === undefined || v === null) return { kind: "absent" };
  if (typeof v === "number") {
    return Number.isInteger(v) ? { kind: "zone", zone: v } : { kind: "invalid", raw: String(v) };
  }
  if (typeof v === "string") {
    const trimmed = v.trim();
    if (trimmed === "") return { kind: "absent" };
    const n = Number(trimmed);
    return Number.isInteger(n) ? { kind: "zone", zone: n } : { kind: "invalid", raw: trimmed };
  }
  return { kind: "invalid", raw: String(v) };
}

/**
 * Three-state read of a `count` argument — the exact mirror of
 * {@link readZoneArg}, and for the exact same reason.
 *
 * The spawn handlers used to read `typeof args.count === "number" ?
 * args.count : 1`. `parse.ts::coerceToken` only turns a CLEAN numeric
 * literal into a `number`, so `/spawn abc` bound `count: "abc"` — a
 * string — and that ternary collapsed it to the same `1` that a bare
 * `/spawn` produces. The bar then rendered `[ok] /spawn ✓` for a typo,
 * having silently created one terminal instead of the N the operator
 * asked for. Identical shape to the zone bug: a field that was SUPPLIED
 * but doesn't parse must never be indistinguishable from a field that
 * was never supplied at all.
 *
 * Non-integers are `invalid` too, not floored. `/spawn 2.7` used to
 * create THREE terminals and then report success, because
 * `spawnVerdict(ids, 2.7)` asks `3 < 2.7` — false. Rounding a count the
 * operator did not write is a guess; naming the bad token is not.
 */
export type CountArgRead =
  | { kind: "absent" }
  | { kind: "invalid"; raw: string }
  | { kind: "count"; count: number };

/**
 * Read a positive-integer count out of an args bag. Accepts a literal
 * integer or its string form; anything else that was actually supplied
 * is `invalid` rather than `absent`.
 */
export function readCountArg(args: Record<string, unknown>, field: string = "count"): CountArgRead {
  const v = args[field];
  if (v === undefined || v === null) return { kind: "absent" };
  if (typeof v === "number") {
    return Number.isInteger(v) ? { kind: "count", count: v } : { kind: "invalid", raw: String(v) };
  }
  if (typeof v === "string") {
    const trimmed = v.trim();
    if (trimmed === "") return { kind: "absent" };
    const n = Number(trimmed);
    return Number.isInteger(n) ? { kind: "count", count: n } : { kind: "invalid", raw: trimmed };
  }
  return { kind: "invalid", raw: String(v) };
}

/**
 * `/spawn-ai <tenant> [count] [account] [context…]` — the tenant as the
 * DEFAULT first parameter.
 *
 * The positional grammar is `count account context`, and a first word that is
 * not a number used to be an `invalid-count` error. That slot is now read as
 * the tenant name instead, so `/spawn-ai bau` spawns one session of the best
 * account under the tenant matching `bau`. Everything after it keeps its old
 * meaning: an optional count, then an optional account (only a known account
 * label or `best`, so a free-form prompt is never mistaken for one), then the
 * context.
 *
 * Returns `null` when the form does not apply: the first word is a number or
 * absent, or `--tenant` was also given (two tenants is a contradiction the
 * existing grammar already reports, not one to guess through).
 */
export function tenantFirstArgs(
  args: Record<string, unknown>,
  accountLabels: readonly string[],
): Record<string, unknown> | null {
  const first = readCountArg(args);
  if (first.kind !== "invalid" || typeof args.count !== "string") return null;
  // One bare word only: `3 best` bound whole into `count` is a malformed count, not a tenant.
  if (/\s/.test(first.raw)) return null;
  // A number-like word (`2.5`) is a malformed count, and a 1-2 letter word is a typo, not a tenant name.
  if (/^[\d.,+-]+$/.test(first.raw) || first.raw.length < 3) return null;
  if (args.tenant !== undefined) return null;
  const rest = [args.account, args.context]
    .filter((v): v is string => typeof v === "string" && v.trim() !== "")
    .join(" ")
    .trim();
  const out: Record<string, unknown> = { ...args, tenant: first.raw };
  delete out.count;
  delete out.account;
  delete out.context;
  let text = rest;
  const num = /^(\d+)(?:\s+(.*))?$/s.exec(text);
  if (num) {
    out.count = num[1];
    text = (num[2] ?? "").trim();
  }
  const acct = /^(\S+)(?:\s+(.*))?$/s.exec(text);
  if (acct) {
    const word = acct[1].toLowerCase();
    if (word === "best" || accountLabels.some((l) => l.toLowerCase() === word)) {
      out.account = acct[1];
      text = (acct[2] ?? "").trim();
    }
  }
  if (text) out.context = text;
  return out;
}

/**
 * Upper bound on a single spawn. `/spawn`, `/spawn-ai` and `/spawn-with` all
 * route through {@link resolveCount}, so declaring it once covers all three.
 *
 * The floor (`>= 1`) was always checked; there was no ceiling at all, and
 * `/spawn 1000` is not a hypothetical — it rendered `✓`, created a thousand
 * PTY subprocesses and a thousand xterm instances, and wedged the page hard
 * enough to need a reboot. A verdict the operator never gets to read is the
 * worst outcome this surface has.
 *
 * 24 rather than a round number, from what the page can actually show: past
 * `full-grid` (9 zones) the layout synthesizes a 3-column scrolling flow-grid
 * (`useZoneLayout.ts::synthesizeFlowGrid`), so 24 is 8 rows of it at the
 * 300px minimum tile height — already ~2400px of grid, and 3x the 8-pane
 * WebGL context budget (`TerminalInstance.tsx`) beyond which panes fall back
 * to slower renderers. Anything past that is a typo, not an intent; anything
 * short of it is a spawn a real operator might mean, and this refuses none of
 * those. Spawning more is still possible — one `/spawn 24` at a time.
 */
export const MAX_SPAWN_COUNT = 24;

/**
 * Resolve a count argument to the number to act on, or to the failure
 * the operator has to see. `absent` defaults to 1 — that is the
 * documented schema default (`"number (>= 1, defaults to 1)"`) and is
 * the one state where guessing is legitimate, because the operator
 * asked for nothing.
 */
function resolveCount(args: Record<string, unknown>): { count: number } | CommandResult<never> {
  const read = readCountArg(args);
  if (read.kind === "invalid") {
    return fail("invalid-count", `"${read.raw}" is not a count`);
  }
  const count = read.kind === "count" ? read.count : 1;
  if (count < 1) return fail("invalid-count", "count must be >= 1");
  if (count > MAX_SPAWN_COUNT) {
    return fail("invalid-count", `count must be <= ${MAX_SPAWN_COUNT} (asked for ${count})`);
  }
  return { count };
}

/**
 * Resolve a TEXT argument to the string to act on, or to the failure the
 * operator has to see — the exact mirror of {@link resolveCount}.
 *
 * `absent` yields `""`, which is the one state where a handler may
 * legitimately fall back to a default: the operator asked for nothing.
 * `invalid` — supplied but empty, or supplied as a non-scalar — is an
 * ERROR, because guessing there is guessing at something the operator
 * did type. That is not hypothetical: `resolveAccountConfigDir` maps
 * `""` to `"best"` and launches the auto-selected Claude account, and
 * `/spawn-ai 2 gmail --tenant=` used to spawn under the device default.
 *
 * `required` additionally rejects `absent`, for the fields whose schema
 * declares no default.
 */
function resolveText(
  args: Record<string, unknown>,
  field: string,
  opts: { required?: boolean } = {},
): { text: string } | { ok: false; code: string; message: string } {
  const read = readTextArg(args, field);
  if (read.kind === "invalid") {
    return {
      ok: false,
      code: "invalid-args",
      message:
        read.raw.trim() === ""
          ? `${field} was supplied but empty`
          : `"${read.raw}" is not a valid ${field}`,
    };
  }
  if (read.kind === "absent") {
    if (opts.required) return { ok: false, code: "invalid-args", message: `${field} is required` };
    return { text: "" };
  }
  return { text: read.text };
}

/**
 * Outcome of resolving a zone argument to a 0-based grid index.
 *
 * `supplied` rides on the resolved states so a handler can tell "the
 * operator asked for THIS zone" from "no zone was named, so the focused
 * one applies" — `/close` needs exactly that distinction to know whether
 * falling back to the active session is legitimate or a silent misfire.
 */
export type ZoneResolution =
  | { kind: "ok"; index: number; supplied: boolean }
  | { kind: "invalid-zone"; raw: string }
  | { kind: "out-of-range"; supplied: boolean };

/**
 * Convert a 1-based zone arg to a 0-based index against a grid of
 * `zoneCount` zones, defaulting to `focusedZone` when no arg was given.
 * Pure — exported so the arg-validation contract is unit-testable
 * without mounting the hook (same split as `resolveTenantArg`).
 */
export function resolveZoneTarget(
  args: Record<string, unknown>,
  focusedZone: number,
  zoneCount: number,
  field: string = "zone",
): ZoneResolution {
  const read = readZoneArg(args, field);
  if (read.kind === "invalid") return { kind: "invalid-zone", raw: read.raw };
  const supplied = read.kind === "zone";
  const index = read.kind === "zone" ? read.zone - 1 : focusedZone;
  if (index < 0 || index >= zoneCount) return { kind: "out-of-range", supplied };
  return { kind: "ok", index, supplied };
}

/** Shared error body for a supplied-but-unparseable zone argument. */
function invalidZone(raw: string): CommandResult<never> {
  return fail("invalid-zone", `"${raw}" is not a zone number`);
}

/**
 * Look up a `configDir` from an `account` arg. `"best"` (or empty string)
 * resolves to the account whose spare weekly capacity is closest to expiring:
 * among accounts under their projected pace, the one furthest through its
 * 7-day window (highest `expected_utilization`), because unused capacity does
 * not roll over past the reset. A roster with no under-pace account falls back
 * to the ratio `utilization / expected_utilization` ascending — a ratio, not a
 * difference, so accounts at different points in their windows stay
 * comparable. See `compareByUsageHeadroom` for the full key. Returns `null`
 * when no matching account exists — handlers surface that as
 * `code: "no-account"`.
 */
function resolveAccountConfigDir(
  account: unknown,
  accounts: readonly AccountUsageInfo[],
): string | null {
  if (accounts.length === 0) return null;
  const raw = typeof account === "string" ? account.trim().toLowerCase() : "";
  if (raw === "" || raw === "best" || raw === "@best") {
    const sorted = [...accounts].sort(compareByUsageHeadroom);
    return sorted[0]?.config_dir ?? null;
  }
  const match = accounts.find(
    (a) =>
      a.label.toLowerCase() === raw ||
      a.config_dir.toLowerCase() === raw ||
      accountShortName(a.label) === raw,
  );
  return match?.config_dir ?? null;
}

/**
 * The name an operator types for an account: the roster label is the config
 * dir's basename (`.claude-iris`), so `iris` is that label minus the leading
 * dots and `claude-` prefix — the same derivation as the runner's
 * `derive_account_name`.
 */
export function accountShortName(label: string): string {
  const stripped = label.toLowerCase().replace(/^\.+/, "");
  return stripped.startsWith("claude-") ? stripped.slice("claude-".length) : stripped;
}

/** A value that can only be a tenant id or a prefix of one: hex and dashes, long enough to be the displayed short form. */
const ID_SHAPED = /^[0-9a-f-]{8,}$/i;

/** A bound tenant's coord slug, as `get_tenant_slugs` serves it. */
export interface TenantSlug {
  tenantId: string;
  slug: string;
}

/**
 * F3 — resolve a `--tenant` argument to a bound tenant id.
 *
 * The backend takes a tenant UUID, but the operator thinks in tenant NAMES, so
 * the value may be any of:
 *  - an exact bound tenant id, or an exact (case-insensitive) slug;
 *  - the short form the UI renders (a prefix of a bound tenant id);
 *  - any substring of a tenant's slug (`bauhaus`, `b2b`, `zeria`).
 *
 * Every non-exact form must pick exactly ONE bound tenant. The id-prefix and
 * slug-substring matches are pooled before that test, so a value that is a hex
 * prefix of one tenant's id AND a substring of another's slug (`b2b` is both
 * shapes) is ambiguous rather than silently resolved to whichever form was
 * tried first. A slug is only consulted for tenants in `candidates`.
 *
 * Returns `{ error }` rather than falling back when the value matches nothing
 * or is ambiguous: silently spawning under a different tenant than the
 * operator typed is precisely the mis-binding this feature exists to
 * prevent. `undefined` input → `{}` (no tenant requested, not an error).
 */
export function resolveTenantArg(
  raw: string | undefined,
  candidates: readonly string[],
  slugs: readonly TenantSlug[] = [],
): { tenantId?: string; error?: string } {
  const value = raw?.trim();
  if (!value) return {};
  if (candidates.includes(value)) return { tenantId: value };
  const lower = value.toLowerCase();
  // Ids compare case-insensitively (a uuid is the same uuid in any case) and
  // the answer is always the CANDIDATE's own spelling.
  const byLower = new Map(candidates.map((c) => [c.toLowerCase(), c] as const));
  const named = slugs.flatMap((s) => {
    const id = byLower.get(s.tenantId.toLowerCase());
    return id ? [{ tenantId: id, slug: s.slug }] : [];
  });
  const idPrefix = new Set<string>();
  for (const c of candidates) if (c.toLowerCase().startsWith(lower)) idPrefix.add(c);
  const exactSlug = named.filter((s) => s.slug.toLowerCase() === lower);
  if (exactSlug.length === 1) {
    // An exact name still loses to a DIFFERENT tenant's id prefix: say so
    // rather than silently choosing between two readings of one word.
    const other = [...idPrefix].filter((id) => id !== exactSlug[0].tenantId);
    if (other.length === 0) return { tenantId: exactSlug[0].tenantId };
  }
  const hits = new Set<string>(idPrefix);
  for (const s of named) if (s.slug.toLowerCase().includes(lower)) hits.add(s.tenantId);
  if (hits.size === 1) return { tenantId: [...hits][0] };
  if (hits.size > 1) {
    const label = (id: string) => {
      const slug = named.find((s) => s.tenantId === id)?.slug;
      return slug ? `${slug} (${id.slice(0, 8)})` : id.slice(0, 8);
    };
    return {
      error: `tenant "${value}" is ambiguous (matches ${[...hits].map(label).join(", ")})`,
    };
  }
  return { error: `no tenant binding matches "${value}"` };
}

/**
 * The `/terminal.mode` verdict. A state report whose sentence is exactly the
 * shared acknowledgement — "entered tmux mode", "left tmux mode — grid
 * restored" — and a noop (`·`, "work mode was already tmux") when the mode was
 * already the requested one, unless that request still opened the Session
 * Manager, which is then the change it reports.
 */
export function workModeEffect(change: WorkModeChange): EffectReport {
  if (change.changed) {
    return change.mode === "tmux"
      ? stateEffect(
          "entered",
          "tmux mode",
          true,
          change.sidebarOpened ? { detail: "session manager opened" } : {},
        )
      : stateEffect("left", "tmux mode", true, { detail: "grid restored" });
  }
  return change.sidebarOpened
    ? stateEffect("opened", "the session manager", true, {
        detail: `already in ${change.mode} mode`,
      })
    : stateEffect(change.mode, "work mode", false);
}

export function useTerminalCommands(ctx: TerminalCommandsContext): void {
  const session = useTerminalSession();
  const {
    tabs,
    activeId,
    setActiveId,
    closeTerminal,
    terminalRefs,
    sessionStates,
    agentVerdicts,
    pageId,
    stateTimeAccum: stateTimeAccumRef,
    zoneLayout,
    workflowGen,
    findingsActions,
    analysis,
  } = session;
  const getPageSession = usePageSessionGetter();
  const transitionEffects = useTransitionEffects();
  // `state` is read, not just dispatched into: several handlers below derive
  // their verdict by comparing the store's CURRENT value against the value
  // they are about to set. A React reducer cannot be read back synchronously
  // after a dispatch, so the honest observation is the pre-state — see the
  // "observed pre-state" note on `/show-shortcuts`.
  const { state: uiState, dispatch: uiDispatch, toggleFocusMode } = useUIStateCx();
  const { labelsAndTags, metrics: metricsRef, eventHistory } = useZoneMetadata();

  /**
   * Helper that converts a 1-based zone arg to a 0-based index against
   * the live grid, defaulting to `zoneLayout.focusedZone` when no arg was
   * given. See {@link resolveZoneTarget} for the three-state contract.
   */
  const resolveZone = (args: Record<string, unknown>): ZoneResolution =>
    resolveZoneTarget(args, zoneLayout.focusedZone, zoneLayout.layout.zones.length);

  // ── 1. /focus ────────────────────────────────────────────────────────
  useCommandAction({
    id: "terminal.focus",
    slash: "/focus",
    label: "Focus zone",
    description:
      "Focus a session by 1-based zone index, or jump to next/prev/needs-input. " +
      "When a zone is maximized this also swaps the maximized view.",
    paramSchema: SCHEMA.focus,
    // Tier-2 patterns: "focus 3", "focus next", "focus prev",
    // "focus previous", "focus needs input", "focus needs-input",
    // "focus needsinput", "next session", "previous session".
    patterns: [
      /^focus\s+(?<target>next|prev|previous|needs[-_ ]?input|\d+)$/i,
      /^(?<target>next|previous|prev)\s+session$/i,
    ],
    handler: async (args: Record<string, unknown>): Promise<CommandResult> => {
      // Normalize the variants the patterns produce so the handler's
      // dispatch stays tight.
      const raw = typeof args.target === "string" ? args.target.toLowerCase() : args.target;
      const target =
        raw === "previous"
          ? "prev"
          : typeof raw === "string" && /^needs[-_ ]?input$/.test(raw)
            ? "needs-input"
            : raw;
      // These two now REPORT whether focus moved, which is the only honest
      // source for it: they land only on OCCUPIED zones — a four-zone grid
      // holding one session has nowhere to go — and re-deriving that here
      // from `layout.zones.length` alone would answer `focused 1 zone` for a
      // no-op, which is the very shape this phase removes.
      if (target === "next" || target === "prev") {
        const moved = target === "next" ? zoneLayout.focusNextZone() : zoneLayout.focusPrevZone();
        return deriveVerdict({
          produced: moved,
          verb: "focused",
          noun: "zone",
          detail: moved.changed ? undefined : "no other session to focus",
        });
      }
      if (typeof target === "string" && isNeedsInputState(target)) {
        // Already honest: `focusNextNeedsInput` returns whether it found one.
        const found = zoneLayout.focusNextNeedsInput(sessionStates);
        return found ? ok(effect("focused", "zone", 1)) : fail("none-needs-input");
      }
      // D9 — a bare `/focus` used to render `✓` for a no-op. `SCHEMA.focus`
      // declares `target` with NO default (unlike `count`, whose schema
      // says "defaults to 1"), so absent is not a state this command can
      // guess from: `resolveZone({zone: undefined})` fell back to the
      // ALREADY-focused zone and reported success. Every other command
      // rejects its absent required arg; this one is now no exception.
      if (target === undefined || target === null || target === "") {
        if (args.zone === undefined || args.zone === null || args.zone === "") {
          return fail(
            "invalid-args",
            "target is required (a zone number, next, prev or needs-input)",
          );
        }
      }
      const zone = resolveZone({ zone: target ?? args.zone });
      if (zone.kind === "invalid-zone") return invalidZone(zone.raw);
      if (zone.kind === "out-of-range") return fail("out-of-range");
      // Observed pre-state: focusing the zone that is ALREADY focused is a
      // no-op, and the operator should be able to see that it was.
      if (zone.index === zoneLayout.focusedZone) {
        return ok(
          effect("focused", "zone", 0, { detail: `zone ${zone.index + 1} was already focused` }),
        );
      }
      zoneLayout.setFocusedZone(zone.index);
      return ok(effect("focused", "zone", 1));
    },
  });

  // ── 2. /spawn ────────────────────────────────────────────────────────
  useCommandAction({
    id: "terminal.spawn",
    slash: "/spawn",
    label: "Spawn plain terminal",
    description: "Spawn N plain PTY tabs in the user's default shell and zone-assign them.",
    // Spends PROCESSES, not money: every tab is a live PTY the operator has
    // to close by hand. Not something a Tier-2 pattern may reach behind a
    // literal slash for another command (`rank.ts::safeToReroute`).
    costly: true,
    paramSchema: SCHEMA.spawn,
    // Tier-2 patterns: "spawn 3", "spawn 3 plain".
    // Ordered BEFORE /spawn-ai's pattern in registration order so
    // `spawn 3 plain` routes to the plain handler rather than being
    // captured by spawn-ai's wider account regex.
    patterns: [/^spawn\s+(?<count>\d+)(?:\s+plain)?$/i],
    handler: async (args: Record<string, unknown>): Promise<CommandResult<string[]>> => {
      const counted = resolveCount(args);
      if ("ok" in counted) return counted;
      const { count } = counted;
      const result = await ctx.spawnPlain(count);
      return spawnVerdict(result, count);
    },
  });

  // ── 3. /spawn-ai (alias /spawn-best) ──────────────────────────────────
  // Single handler covers both wire ids (`create-ai-session` and
  // `create-best-account`) via the `account: "best"` collapse decision.
  useCommandAction({
    id: "terminal.spawn-ai",
    slash: "/spawn-ai",
    aliases: ["/spawn-best"],
    label: "Spawn AI session",
    // The one action on this page that SPENDS. `rank.ts::chooseTier` reads
    // it: a literal `/spawn 3 best` is never rerouted here behind the
    // operator's back — it errors and NAMES this command instead.
    costly: true,
    description:
      'Spawn N Claude CLI sessions in a specific account. account="best" picks the ' +
      "lowest-utilization account. context (optional) is typed after `claude` starts.",
    paramSchema: SCHEMA.spawnAi,
    // Tier-2 patterns:
    //   "spawn-ai 3 best"            → count=3, account=best
    //   "spawn-ai 3 best do the X"   → count=3, account=best, context="do the X"
    //   "spawn 3 best"               → count=3, account=best   (natural form)
    //   "spawn 3 claude"             → count=3, account="claude" (handler
    //                                   maps via resolveAccountConfigDir;
    //                                   "claude" is not a real label, falls
    //                                   through to fail("no-account") which
    //                                   surfaces a clear error rather than
    //                                   silently launching the wrong account)
    patterns: [
      /^spawn-ai\s+(?<count>\d+)\s+(?<account>[\w-]+|best)(?:\s+(?<context>.+))?$/i,
      /^spawn\s+(?<count>\d+)\s+(?<account>best|claude|[\w-]+)$/i,
    ],
    handler: async (rawArgs: Record<string, unknown>): Promise<CommandResult<string[]>> => {
      const startedByPerson = personActsNow();
      // The tenant is the default first parameter: `/spawn-ai bau`.
      const args =
        tenantFirstArgs(
          rawArgs,
          ctx.accounts.flatMap((a) => [a.label, accountShortName(a.label)]),
        ) ?? rawArgs;
      const counted = resolveCount(args);
      if ("ok" in counted) return counted;
      const { count } = counted;
      // Through `resolveText`, not `textArg`: an account SUPPLIED but
      // empty (`{account: {}}`, `--account=`) used to read back as absent,
      // and `resolveAccountConfigDir` maps absent to "best" — silently
      // launching the auto-selected account for a value the operator
      // did type. Absent still means "best"; supplied-but-empty is an error.
      const accountRead = resolveText(args, "account");
      if ("ok" in accountRead) return accountRead;
      const configDir = resolveAccountConfigDir(accountRead.text, ctx.accounts);
      if (!configDir) return fail("no-account", "no matching Claude account");
      // F3 — `--tenant` is DECLARED as a flag (`SCHEMA.spawnAi["--tenant"]`)
      // and is extracted by `parse.ts::applyDeclaredFlags`, which the
      // CommandBar runs on every route's args. This handler used to carry
      // its own `splitTenantFlag` regex to recover the flag out of `context`
      // on the Tier-2 route; that was a per-flag patch for a per-route
      // defect, so it fixed `--tenant` and left the next declared flag to
      // rediscover the bug. Deleted in favour of the route-independent
      // extraction — see `applyDeclaredFlags`.
      const context = textArg(args, "context") || undefined;
      // Three-state read for the tenant. `--tenant=` binds `""`, which read
      // back as ABSENT under a two-state read and spawned under the device
      // default — the exact mis-binding this feature exists to prevent.
      const tenantRead = resolveText(args, "tenant");
      if ("ok" in tenantRead) return tenantRead;
      const rawTenant = tenantRead.text.trim() || undefined;
      let slugs: readonly TenantSlug[] = [];
      let namesUnread = "";
      if (rawTenant && !ctx.tenantCandidates.includes(rawTenant) && ctx.tenantSlugs) {
        try {
          slugs = await ctx.tenantSlugs();
        } catch (e) {
          namesUnread = describeThrown(e, "tenant names could not be read");
        }
      }
      if (namesUnread && rawTenant && !ID_SHAPED.test(rawTenant)) {
        // The name lookup failed, so a fragment cannot be told apart from an
        // id prefix that happens to share its letters (`ce` is both). Only an
        // id-shaped value is attempted offline; anything else is refused
        // instead of being matched against ids by accident.
        return fail(
          "unknown-tenant",
          `tenant names could not be read (${namesUnread}); pass an id or an 8+ character id prefix`,
        );
      }
      const { tenantId, error } = resolveTenantArg(rawTenant, ctx.tenantCandidates, slugs);
      if (error) return fail("unknown-tenant", error);
      const result = await ctx.spawnAi(count, configDir, context, tenantId, { startedByPerson });
      return spawnVerdict(result, count, "AI sessions");
    },
  });

  // ── 4. /spawn-with ────────────────────────────────────────────────────
  useCommandAction({
    id: "terminal.spawn-with",
    slash: "/spawn-with",
    label: "Spawn terminal with command",
    description: "Spawn N plain PTY tabs and auto-type the given shell command into each.",
    // Strictly more than `/spawn`: N PTYs AND an arbitrary shell command
    // typed into each of them.
    costly: true,
    paramSchema: SCHEMA.spawnWith,
    handler: async (args: Record<string, unknown>): Promise<CommandResult<string[]>> => {
      const counted = resolveCount(args);
      if ("ok" in counted) return counted;
      const { count } = counted;
      // `required: true` — SCHEMA.spawnWith declares no default for
      // `command`, so absent is an error, and so is supplied-but-empty.
      const commandRead = resolveText(args, "command", { required: true });
      if ("ok" in commandRead) return fail("invalid-command", commandRead.message);
      const { text: command } = commandRead;
      const result = await ctx.spawnPlain(count, command);
      return spawnVerdict(result, count);
    },
  });

  // ── 5. /approve-all ───────────────────────────────────────────────────
  // Sends `y\r` to every PTY whose session-state is `needs-input`. Mirrors
  // the inline writer at `useKeyboardShortcuts.ts:142-151` (Ctrl+Shift+
  // Enter); the keyboard handler stays untouched in Phase 1b. Phase 9
  // will collapse the two paths through this registry handler.
  useCommandAction({
    id: "terminal.approve-all",
    slash: "/approve-all",
    label: "Approve all needs-input sessions",
    // The most irreversible action on this page. It writes `y\r` into EVERY
    // waiting PTY, so it can answer yes on an agent's behalf to a prompt
    // that was itself asking to destroy something — and there is no undo for
    // a keystroke already delivered to a subprocess.
    destructive: true,
    description:
      "Sends 'y' followed by Enter to every session a hook reports as asking for " +
      "permission. Panes whose needs-input is only inferred from the screen are " +
      "skipped and listed. Same behavior as Ctrl+Shift+Enter.",
    paramSchema: SCHEMA.empty,
    patterns: [/^approve(?:\s+all)?$/i, /^yes\s+all$/i],
    handler: async (): Promise<CommandResult<EffectReport>> => {
      // Only panes an EVENT reports as asking for permission are typed into
      // (`isAuthoritativePermissionAsk`, via `partitionPermissionAsks`). A
      // screen-inferred needs-input is listed as skipped, never approved.
      const { actionable: waiting, skippedInferred } = partitionPermissionAsks(
        tabs,
        sessionStates,
        agentVerdicts,
      );
      // The count comes from DELIVERY, not from intent. `ctx.approveAll`
      // awaits each pane's `TerminalWriteResult` and counts the envelopes
      // that said the bytes reached a process; see `../approveAll.ts` for why
      // an unreported write is a failure and is never retried.
      const report = await ctx.approveAll(
        waiting.map((t) => t.id),
        "y\r",
      );
      // `requested` is deliberately OMITTED rather than set to
      // `waiting.length`. A shortfall here is not the operator asking for
      // something that could not be done — they asked for "all", and "all"
      // was zero, or was three of which one pane is dead. Failing the whole
      // command would hide the two approvals that DID land, and there is no
      // retry that is safe (a second `y\r` answers a prompt nobody read).
      // So it is a success that states both numbers, and the status line
      // renders a partial delivery differently from a complete one.
      return ok(
        effect("approved", "session", report.delivered, {
          requested: report.targeted,
          detail:
            [
              report.delivered === report.targeted ? "" : describeUndelivered(report),
              describeSkippedInferred(skippedInferred),
            ]
              .filter(Boolean)
              .join("; ") || undefined,
        }),
      );
    },
  });

  // ── 6. /maximize ──────────────────────────────────────────────────────
  useCommandAction({
    id: "terminal.maximize",
    slash: "/maximize",
    label: "Maximize / restore zone",
    description:
      "Toggle maximize for the given zone (1-based), or the currently focused zone " +
      "when no argument is provided. Calling on the already-maximized zone restores.",
    paramSchema: SCHEMA.maximize,
    patterns: [/^maximize(?:\s+(?<zone>\d+))?$/i, /^fullscreen(?:\s+(?<zone>\d+))?$/i],
    handler: async (args: Record<string, unknown>): Promise<CommandResult> => {
      // tmux work mode already shows one session at full size and the layout
      // ignores maximize there: refuse by name, exactly as the UI Bridge
      // maximize actions do, rather than report a change nothing made.
      if (zoneLayout.workMode === "tmux") return fail("tmux-mode", MAXIMIZE_IN_TMUX_ERROR);
      const zone = resolveZone(args);
      if (zone.kind === "invalid-zone") return invalidZone(zone.raw);
      if (zone.kind === "out-of-range") return fail("out-of-range");
      // A toggle always changes something, so the useful report is WHICH way
      // it went — `maximized`/`restored` is the distinction the operator is
      // actually looking for after typing the same command twice.
      const wasMaximized = zoneLayout.maximizedZone === zone.index;
      zoneLayout.toggleMaximize(zone.index);
      return ok(
        stateEffect(wasMaximized ? "restored" : "maximized", `zone ${zone.index + 1}`, true),
      );
    },
  });

  // ── 7. /close ─────────────────────────────────────────────────────────
  // `destructive: true` is live TODAY through `rank.ts::safeToReroute` — no
  // Tier-2 pattern may reroute a literal slash for another command into it.
  // Per plan §5(3) a single-target close uses Undo instead of a confirm: the
  // manager's `closeTerminal` owns it (the tab leaves its zone at once, the
  // PTY is killed only after the 10 s Undo toast expires — see
  // `pendingCloseReducer.ts`), so this command gets it by calling the default
  // close rather than by declaring anything.
  useCommandAction({
    id: "terminal.close",
    slash: "/close",
    label: "Close session",
    // Kills a live PTY — after the 10 s Undo window, during which Undo puts
    // the session back in its zone with the process untouched.
    destructive: true,
    description:
      "Close a session by tab id (preferred when known) or 1-based zone index. " +
      "Without args, closes the currently focused session.",
    paramSchema: SCHEMA.close,
    patterns: [/^close(?:\s+(?<zone>\d+))?$/i],
    handler: async (args: Record<string, unknown>): Promise<CommandResult> => {
      // D4 — a tab id that names no live session used to render `✓`:
      // closing an unknown id changes nothing (there is no tab to remove,
      // and the backend's rejection of the close is swallowed), and because
      // tabId takes precedence the zone the operator ALSO named was
      // discarded — so `/close 2 --tabId=bogus` reported success having
      // closed nothing at all. Membership is checked before acting, and the
      // error names the id, in the voice of `/focus bogus`.
      const tabIdRead = resolveText(args, "tabId");
      if ("ok" in tabIdRead) return tabIdRead;
      const explicitTabId = tabIdRead.text || null;
      if (explicitTabId) {
        if (!tabs.some((t) => t.id === explicitTabId)) {
          return fail("unknown-tab", `"${explicitTabId}" is not an open tab id`);
        }
        return ok(closedOne(explicitTabId, closeTerminal(explicitTabId)));
      }
      const zone = resolveZone(args);
      if (zone.kind === "invalid-zone") return invalidZone(zone.raw);
      // Falling back to the active session is only legitimate when NO
      // zone was named. A named zone outside the grid (`/close 99`) is an
      // error; an out-of-range DEFAULT (focused zone left past a shrunken
      // grid) named nothing, so the active session is still the target.
      if (zone.kind === "out-of-range") {
        if (zone.supplied) return fail("out-of-range");
        if (!activeId) return fail("no-target", "no session to close");
        return ok(closedOne(activeId, closeTerminal(activeId)));
      }
      // A named-but-EMPTY zone must say so rather than closing whatever
      // happens to be active — closing the wrong session is the one
      // mistake this command can't undo.
      const tabId = zoneLayout.assignments[zone.index] ?? (zone.supplied ? null : activeId);
      if (!tabId) {
        return fail(
          "no-target",
          zone.supplied ? `zone ${zone.index + 1} has no session` : "no session to close",
        );
      }
      return ok(closedOne(tabId, closeTerminal(tabId)));
    },
  });

  // ── 8. /layout ────────────────────────────────────────────────────────
  useCommandAction({
    id: "terminal.layout",
    slash: "/layout",
    label: "Change layout preset",
    description:
      `Set the zone-grid layout preset. Accepts ${LAYOUT_IDS.join(", ")}, or a window count: ` +
      "1 single, 2 split, 3 triptych, 4 quad, 5-6 six-pack, 7-9 full-grid, 10+ flow-grid.",
    paramSchema: SCHEMA.layout,
    // Named-group form so the preset is bound to `args.preset` for both
    // pattern and slash-form invocations.
    patterns: [
      /^layout\s+(?<preset>single|split|triptych|quad|1-plus-4|six-?pack|command-center|full-?grid|flow-?grid|[1-9]\d?)$/i,
      /^(?<preset>single|split|triptych|quad|1-plus-4|six-?pack|command-center|full-?grid|flow-?grid)\s+layout$/i,
    ],
    handler: async (args: Record<string, unknown>): Promise<CommandResult> => {
      // ONE resolver with the `select-layout` bridge action: preset ids, their
      // unhyphenated spellings, and a window count (`4` → quad).
      // `setLayoutId` drops an unknown id silently, so an unvalidated
      // preset here reads as success while nothing moved. Same shape as
      // /select-by-state: name the accepted set in the error.
      const normalized = resolveLayoutArg(textArg(args, "preset"));
      if (normalized === null) {
        return fail(
          "invalid-preset",
          `preset must be one of: ${LAYOUT_IDS.join(", ")}, or a window count of 1 or more`,
        );
      }
      // `--page` targets a page other than the one on screen. Every page keeps
      // a mounted scope, so its own `zoneLayout` and `tabs` are live; an id
      // with no scope is refused rather than falling back to the active page,
      // which would re-grid the page the operator is looking at instead.
      const pageArg = readTextArg(args, "page");
      if (pageArg.kind === "invalid") return fail("no-page", "--page needs a page id");
      const target =
        pageArg.kind === "text" && pageArg.text !== pageId
          ? getPageSession(pageArg.text)
          : { zoneLayout, tabs };
      if (target === null) {
        return fail(
          "no-page",
          `no terminal page with id ${pageArg.kind === "text" ? pageArg.text : ""}`,
        );
      }
      const { zoneLayout: targetLayout, tabs: targetTabs } = target;
      // The request source. Only `operator` and `auto` are a caller's to send:
      // `restore` is the mount path's, and keeps whatever origin is stored.
      const originArg = readTextArg(args, "origin");
      if (originArg.kind === "invalid") {
        return fail("invalid-origin", '--origin needs "operator" or "auto"');
      }
      const source =
        originArg.kind === "text" ? parseLayoutOriginArg(originArg.text) : ("operator" as const);
      if (source === null) {
        return fail(
          "invalid-origin",
          `origin must be "operator" or "auto" (got "${originArg.kind === "text" ? originArg.text : ""}")`,
        );
      }
      // An `auto` request is a no-op in tmux mode (`useZoneLayout::setLayoutId`:
      // only an operator request means "give me a grid"). Reporting `✓` over a
      // page that did not move is the dishonest verdict this handler exists to
      // avoid, so it is refused, naming the request that would work.
      if (source === "auto" && targetLayout.workMode === "tmux") {
        return fail(
          "tmux-mode",
          "the page is in tmux work mode, which an auto-origin layout request does not leave; " +
            "send origin operator to take it back to a grid",
        );
      }
      // Observed pre-state, read off `layoutId` (the STATE `setLayoutId`
      // writes) rather than `layout.id` (derived, and synthesized for the
      // past-9 flow grid).
      // What the grid will actually SETTLE at.
      //
      // `useZoneLayout`'s auto-grow effect (`computeAutoGrowLayoutId`) fires on
      // `[layoutId, tabIds.length]` and overrides the preset whenever the live
      // tabs overflow its capacity — deliberately, since every live session
      // must render in a zone. So `setLayoutId("quad")` with 8 live tabs is
      // followed, before the operator can read the status line, by a re-apply
      // to `full-grid`. The handler compared against `zoneLayout.layoutId` and
      // reported a green `changed 1 layout — quad` over a NINE-ZONE grid that
      // was not quad and never would be. Repeated runs never reached the noop
      // arm, because `layoutId` was never `quad` by the time the next one ran.
      //
      // Calling the same pure function the effect calls is what makes the
      // verdict name the grid the operator got. It is imported from
      // `useZoneLayout` rather than re-derived here for the obvious reason: a
      // second copy of the capacity rule would drift from the first, which is
      // the shape of this defect one level up.
      //
      // `/layout` is an operator request, so in tmux mode it EXITS to the grid
      // (`useZoneLayout::setLayoutId`) — the grid it lands in is a grid-mode
      // one, and auto-grow is predicted for grid mode accordingly. Leaving the
      // mode is itself a change, so it never reports the noop arm, and the
      // detail says the mode was left rather than letting the swap to a grid
      // pass as a plain preset change.
      const leftTmux = targetLayout.workMode === "tmux";
      const grown = computeAutoGrowLayoutId(normalized, targetTabs.length, "grid");
      const effective = grown ?? normalized;
      const wasAlready = !leftTmux && targetLayout.layoutId === effective;
      // The call is UNCONDITIONAL, and deliberately so. `setLayoutId`
      // delegates to `applyLayout`, which does three things besides writing
      // the id: it clears the maximized zone, re-flows unassigned tabs into
      // empty zones (`applyLayoutAssignments`), and clamps the focused zone.
      // So re-applying the CURRENT preset is a real operation — it is how an
      // operator un-maximizes and places unassigned tabs (a tab in one of the
      // layout's zones never moves: zone metadata is keyed by index) — so
      // short-circuiting it on `layoutId` equality would have deleted that, including
      // for `ZoneLayoutPicker`, which routes its clicks through this handler.
      // What was dishonest was never the call; it was reporting the same `✓`
      // whether or not the PRESET moved.
      // Read before the request, as the hook's rule is: an `auto` request
      // takes the page only when it changes the layout id.
      const originBefore = reportLayoutOrigin(targetLayout.layoutOrigin);
      const originAfter = predictLayoutOrigin(targetLayout, normalized, source, effective);
      targetLayout.setLayoutId(normalized, { source });
      const layoutDetail =
        grown !== null
          ? `grew to ${grown} — ${targetTabs.length} sessions do not fit ${normalized}`
          : wasAlready
            ? `already ${normalized}; re-applied`
            : normalized;
      // Whether the runner may trim the page is a change of its own, in either
      // direction: an `auto` request that takes the page hands it to the
      // runner, and an operator request re-asserting an `auto` page's own
      // layout takes it back (it never trims again). Both are named, and both
      // count, even when the grid kept its preset. An `auto` request that
      // re-asserts a page's own layout takes nothing, and saying
      // "runner-owned" there would be a success that did not happen. A
      // `legacy` page already reads as `operator` to the trim, so an operator
      // request over one changes nothing worth naming.
      const trimmableBefore = originBefore === "auto";
      const trimmableAfter = originAfter === "auto";
      // A request auto-grow overrides is the third case: the grow is the
      // runner's own `auto` request, so the page ends runner-owned whoever
      // sent this one — said as such, so an operator does not read the grown
      // grid as one they pinned.
      const ownership =
        source === "auto"
          ? trimmableAfter
            ? "; runner-owned (auto-trims)"
            : `; origin kept (${originAfter}) — an auto request does not take a layout it leaves unchanged`
          : trimmableAfter
            ? "; runner-owned (auto-trims)"
            : trimmableBefore
              ? "; origin operator (no longer auto-trims)"
              : "";
      const ownedDetail = `${layoutDetail}${ownership}`;
      const detail = leftTmux ? `left tmux mode — ${ownedDetail}` : ownedDetail;
      const handedOver = trimmableBefore !== trimmableAfter;
      return ok(effect("changed", "layout", wasAlready && !handedOver ? 0 : 1, { detail }));
    },
  });

  // ── 8b. /terminal.mode ────────────────────────────────────────────────
  // Grid ⇄ tmux work mode. The decision, the Session Manager side effect and
  // the acknowledgement sentence all come from `applyWorkModeRequest`, the
  // rule the CommandBar toggle, Ctrl+Shift+Y and the UI Bridge action share,
  // so the four surfaces cannot report different things for one change.
  useCommandAction({
    id: "terminal.mode",
    slash: "/terminal.mode",
    aliases: ["/work-mode"],
    label: "Switch terminal work mode",
    description:
      "Switch between grid mode (every session in a zone) and tmux mode (one session on screen, the rest live off-screen; the session manager opens as its navigator). No argument toggles.",
    paramSchema: SCHEMA.mode,
    patterns: [/^(?<mode>tmux|grid)\s+mode$/i, /^work\s+mode\s+(?<mode>tmux|grid)$/i],
    handler: async (args: Record<string, unknown>): Promise<CommandResult<EffectReport>> => {
      const parsed = parseWorkModeRequest(args.mode);
      if (!parsed.ok) return fail("invalid-mode", parsed.error);
      const change = applyWorkModeRequest(
        {
          workMode: zoneLayout.workMode,
          enterTmuxMode: zoneLayout.enterTmuxMode,
          exitTmuxMode: zoneLayout.exitTmuxMode,
          showSidebar: workflowGen.showSidebar,
          setShowSidebar: workflowGen.setShowSidebar,
        },
        parsed.request,
      );
      return ok(workModeEffect(change));
    },
  });

  // ── 9. /restart ───────────────────────────────────────────────────────
  // State-gated handler — surfaces `not-restartable` per the audit's
  // §"Per-action success criterion checks" so the CommandBar can show
  // a friendly error instead of a silent no-op.
  useCommandAction({
    id: "terminal.restart",
    slash: "/restart",
    label: "Restart session in zone",
    // Retires the finished pane once its replacement is up; the old pane's
    // output is gone.
    destructive: true,
    description:
      "Restart the session in the given zone (1-based) or the focused zone: a Claude session " +
      "is resumed, any other pane gets a new shell. " +
      "Only available when the session is in 'completed' or 'error' state.",
    paramSchema: SCHEMA.restart,
    patterns: [/^restart(?:\s+(?<zone>\d+))?$/i],
    handler: async (args: Record<string, unknown>): Promise<CommandResult> => {
      const zone = resolveZone(args);
      if (zone.kind === "invalid-zone") return invalidZone(zone.raw);
      if (zone.kind === "out-of-range") return fail("out-of-range");
      const tabId = zoneLayout.assignments[zone.index];
      const state = tabId ? (sessionStates[tabId] ?? "unknown") : "unknown";
      if (tabId && tabs.some((t) => t.id === tabId && t.remote != null)) {
        return fail("not-restartable", REMOTE_RESTART_REFUSAL);
      }
      if (state !== "completed" && state !== "error") {
        return fail("not-restartable", `session state is ${state}`);
      }
      // AWAITED, and its outcome read. `handleRestartInZone` brings the
      // replacement up first and retires the old pane only once it is there —
      // so a resume that did not come back, or `createTerminal` returning null
      // (the resource gate refusing below the free-commit floor, or the
      // operator declining the override), leaves the ORIGINAL pane in place. The un-awaited void call
      // rendered `✓` for exactly that, which told the operator their errored
      // session had been replaced when it had not.
      const restarted = await transitionEffects.handleRestartInZone(zone.index);
      if (
        !restarted.restarted &&
        (restarted.reason === "resume-failed" || restarted.reason === "resume-declined")
      ) {
        return fail(restarted.reason, restarted.detail);
      }
      return deriveVerdict({
        produced: restarted,
        requested: 1,
        verb: "restarted",
        noun: "session",
        code: "restart-failed",
      });
    },
  });

  // ── 10. /swap ────────────────────────────────────────────────────────
  // Replaces today's two-chord Ctrl+Shift+X workflow (mark source, focus
  // dest, swap). Single invocation; no mode tracking. Per the audit
  // table this is the second marquee CommandBar win after /spawn-ai.
  useCommandAction({
    id: "terminal.swap",
    slash: "/swap",
    label: "Swap two zones",
    description: "Swap the tab assignments of two zones (1-based indices).",
    paramSchema: SCHEMA.swap,
    patterns: [/^swap\s+(?<a>\d+)\s+(?<b>\d+)$/i],
    handler: async (args: Record<string, unknown>): Promise<CommandResult> => {
      const a = readZoneArg(args, "a");
      const b = readZoneArg(args, "b");
      if (a.kind === "invalid") return invalidZone(a.raw);
      if (b.kind === "invalid") return invalidZone(b.raw);
      if (a.kind === "absent" || b.kind === "absent") {
        return fail("invalid-args", "a and b required");
      }
      const aIdx = a.zone - 1;
      const bIdx = b.zone - 1;
      const maxIdx = zoneLayout.layout.zones.length;
      if (aIdx < 0 || aIdx >= maxIdx || bIdx < 0 || bIdx >= maxIdx) {
        return fail("out-of-range");
      }
      if (aIdx === bIdx) {
        return ok(effect("swapped", "zone", 0, { detail: "both indices name the same zone" }));
      }
      const aTabId = zoneLayout.assignments[aIdx];
      const bTabId = zoneLayout.assignments[bIdx];
      // Observed pre-state: `/swap 3 4` between two EMPTY zones calls
      // `assignTabToZone` zero times and moved nothing, and used to render
      // the same `✓` as a swap that moved two sessions.
      let moved = 0;
      if (aTabId) {
        zoneLayout.assignTabToZone(bIdx, aTabId);
        moved += 1;
      }
      if (bTabId) {
        zoneLayout.assignTabToZone(aIdx, bTabId);
        moved += 1;
      }
      return ok(effect("moved", "session", moved));
    },
  });

  // ── Phase 9b — ZoneStatusBar migration slice ────────────────────────
  // Seven preference-toggle + zone-op actions that previously only had
  // ZoneStatusBar button homes (and partial keyboard-shortcut coverage).
  // Adding them to the registry makes them invokable from CommandBar /
  // palette / Tier-3, paving the way to delete the corresponding
  // ZoneStatusBar buttons in a follow-up commit. Each handler calls the
  // SAME underlying context function the existing button click does, so
  // both surfaces stay in lockstep until the button comes out.

  // 11. /focus-mode — toggle the "fade unfocused zones" overlay
  useCommandAction({
    id: "terminal.toggle-focus-mode",
    slash: "/focus-mode",
    aliases: ["/toggle-focus-mode"],
    label: "Toggle focus mode",
    description:
      "Dim every zone except the focused one (and those in needs-input/error). " +
      "Same as Ctrl+Shift+D and the Eye icon in ZoneStatusBar.",
    paramSchema: SCHEMA.empty,
    patterns: [/^focus[ -]mode$/i, /^toggle\s+focus[ -]mode$/i],
    handler: async (): Promise<CommandResult<EffectReport>> => {
      // A toggle always changes the flag, so `affected` is always 1; what the
      // operator needs is WHICH WAY it went, which the observed pre-state
      // gives. `toggleFocusMode()` is a `dispatch`, which cannot be read back
      // synchronously — the pre-state is the honest observation available.
      const wasOn = uiState.focusMode;
      toggleFocusMode();
      return ok(stateEffect(wasOn ? "disabled" : "enabled", "focus mode", true));
    },
  });

  // 12. /auto-focus — toggle auto-focus-on-needs-input
  useCommandAction({
    id: "terminal.toggle-auto-focus",
    slash: "/auto-focus",
    aliases: ["/toggle-auto-focus"],
    label: "Toggle auto-focus on needs-input",
    description:
      "When ON, the grid automatically focuses the next session that enters " +
      "needs-input state. Same as Ctrl+Shift+A and the Focus icon in ZoneStatusBar.",
    paramSchema: SCHEMA.empty,
    patterns: [/^auto[ -]focus$/i, /^toggle\s+auto[ -]focus$/i],
    handler: async (): Promise<CommandResult<EffectReport>> => {
      const wasOn = transitionEffects.autoFocusNeedsInput;
      transitionEffects.toggleAutoFocus();
      return ok(stateEffect(wasOn ? "disabled" : "enabled", "auto-focus", true));
    },
  });

  // 13. /sound — toggle audible needs-input/error notifications
  //
  // `/mute` and `/unmute` are NOT aliases of this toggle. They used to be,
  // which made each of them invert the setting on every repeat — `/mute`
  // twice left the sound ON. They are separate set-state actions below;
  // this one stays the honest toggle.
  useCommandAction({
    id: "terminal.toggle-sound",
    slash: "/sound",
    aliases: ["/toggle-sound"],
    label: "Toggle sound notifications",
    description:
      "Audible chimes when a session enters needs-input or error. Same as " +
      "Ctrl+Shift+S and the speaker icon in ZoneStatusBar.",
    paramSchema: SCHEMA.empty,
    patterns: [/^toggle\s+sound$/i, /^sound$/i],
    handler: async (): Promise<CommandResult<EffectReport>> => {
      const wasOn = transitionEffects.soundEnabled;
      transitionEffects.toggleSound();
      return ok(stateEffect(wasOn ? "muted" : "unmuted", "sound", true));
    },
  });

  // 13b. /mute — set sound notifications OFF (idempotent)
  useCommandAction({
    id: "terminal.mute",
    slash: "/mute",
    label: "Mute sound notifications",
    description:
      "Turn audible needs-input/error chimes OFF. Idempotent — running it " +
      "again leaves the sound muted.",
    paramSchema: SCHEMA.empty,
    patterns: [/^mute$/i],
    handler: async (): Promise<CommandResult<EffectReport>> => {
      // The idempotence is the whole point of this action existing separately
      // from `/sound`, and it is now VISIBLE: a second `/mute` reports
      // "sound was already muted" rather than the check-mark that made it
      // indistinguishable from the first.
      const wasOn = transitionEffects.soundEnabled;
      if (wasOn) transitionEffects.toggleSound();
      return ok(stateEffect("muted", "sound", wasOn));
    },
  });

  // 13c. /unmute — set sound notifications ON (idempotent)
  useCommandAction({
    id: "terminal.unmute",
    slash: "/unmute",
    label: "Unmute sound notifications",
    description:
      "Turn audible needs-input/error chimes ON. Idempotent — running it " +
      "again leaves the sound on.",
    paramSchema: SCHEMA.empty,
    patterns: [/^unmute$/i],
    handler: async (): Promise<CommandResult<EffectReport>> => {
      const wasOn = transitionEffects.soundEnabled;
      if (!wasOn) transitionEffects.toggleSound();
      return ok(stateEffect("unmuted", "sound", !wasOn));
    },
  });

  // 14. /auto-restart — toggle auto-restart-completed-sessions
  // Mirrors ZoneStatusBar's onToggleAutoRestart: flips the boolean AND
  // persists the new value to instanceStorage under the same key the
  // existing button uses (`zone-auto-restart`) so both paths stay in
  // sync across reloads.
  useCommandAction({
    id: "terminal.toggle-auto-restart",
    slash: "/auto-restart",
    aliases: ["/toggle-auto-restart"],
    label: "Toggle auto-restart of completed sessions",
    description:
      "When ON, sessions that exit cleanly are immediately respawned with the " +
      "same launch command. Useful for headless polling agents. Same as the " +
      "RefreshCw icon in ZoneStatusBar.",
    paramSchema: SCHEMA.empty,
    patterns: [/^auto[ -]restart$/i, /^toggle\s+auto[ -]restart$/i],
    handler: async (): Promise<CommandResult<EffectReport>> => {
      const wasOn = transitionEffects.autoRestart;
      transitionEffects.setAutoRestart((prev: boolean) => {
        const next = !prev;
        instanceStorage.setItem("zone-auto-restart", String(next));
        return next;
      });
      return ok(stateEffect(wasOn ? "disabled" : "enabled", "auto-restart", true));
    },
  });

  // 15. /sort-zones — reorder zones by state
  useCommandAction({
    id: "terminal.sort-zones",
    slash: "/sort-zones",
    aliases: ["/sort"],
    label: "Sort zones by state",
    description:
      "Reorder zones so needs-input lands first, then error, working, idle, " +
      "completed. Same as the ArrowUpDown icon in ZoneStatusBar.",
    paramSchema: SCHEMA.empty,
    patterns: [/^sort(?:\s+zones)?$/i],
    handler: async (): Promise<CommandResult<EffectReport>> => {
      // `sortZones` now reports how many assignments it MOVED. An
      // already-sorted grid moves nothing and says so.
      const { moved, total } = ctx.sortZones();
      return ok(
        effect("moved", "zone", moved, {
          detail: moved === 0 && total > 0 ? "grid was already sorted" : undefined,
        }),
      );
    },
  });

  // 16. /export-all — export every session's transcript
  useCommandAction({
    id: "terminal.export-all",
    slash: "/export-all",
    aliases: ["/export"],
    label: "Export all session output",
    description:
      "Save every visible session's terminal output to a file. Same as the " +
      "Download icon in ZoneStatusBar.",
    paramSchema: SCHEMA.empty,
    patterns: [/^export(?:\s+all)?$/i],
    handler: async (): Promise<CommandResult<EffectReport>> => {
      // AWAITED. The void version returned before the save dialog had even
      // been answered, so success was rendered for an export the operator
      // went on to cancel -- and for one that threw on write.
      const out = await ctx.exportAll();
      if (out.error) return fail("export-failed", out.error);
      if (out.cancelled) {
        return ok(effect("exported", "session", 0, { detail: "save dialog dismissed" }));
      }
      return ok(effect("exported", "session", out.exported));
    },
  });

  // 17. /shortcuts — open the keyboard-shortcuts overlay
  useCommandAction({
    id: "terminal.show-shortcuts",
    slash: "/shortcuts",
    aliases: ["/keys", "/help"],
    label: "Show keyboard shortcuts",
    description:
      "Open the keyboard-shortcuts cheat sheet overlay. Same as Ctrl+Shift+? " +
      "and the Keyboard icon in ZoneStatusBar.",
    paramSchema: SCHEMA.empty,
    patterns: [/^shortcuts$/i, /^keys$/i, /^help$/i],
    handler: async (): Promise<CommandResult<EffectReport>> => {
      // Observed pre-state. A reducer cannot be read back synchronously after
      // a dispatch, so "was it already open" is the observation available --
      // and it is the one that matters, because `SET_SHOW_SHORTCUTS: true` on
      // an already-open overlay changes nothing at all.
      const wasOpen = uiState.showShortcutsOverlay;
      uiDispatch({ type: "SET_SHOW_SHORTCUTS", payload: true });
      return ok(stateEffect("opened", "the shortcuts overlay", !wasOpen));
    },
  });

  // ── Phase 9d — ZoneStatusBar migration slice 2 ──────────────────────
  // 7 more actions for the simplest workflow-toggle / preference-toggle
  // controls. Same pattern as Phase 9b: each handler calls the same
  // closure the existing ZSB button does, so both surfaces stay in
  // lockstep until the buttons come out (in the same commit /
  // subsequent commit). Pairs with the ZSB button deletions below.

  // 18. /sessions — toggle the Claude Code sessions sidebar
  useCommandAction({
    id: "terminal.toggle-sessions-sidebar",
    slash: "/sessions",
    aliases: ["/toggle-sessions"],
    label: "Toggle sessions sidebar",
    description:
      "Open/close the SessionManagerPanel — browses Claude Code sessions for resume / inspection.",
    paramSchema: SCHEMA.empty,
    patterns: [/^sessions$/i, /^toggle\s+sessions$/i],
    handler: async (): Promise<CommandResult<EffectReport>> => {
      const wasOpen = workflowGen.showSidebar;
      workflowGen.setShowSidebar((v: boolean) => !v);
      return ok(stateEffect(wasOpen ? "closed" : "opened", "the sessions sidebar", true));
    },
  });

  // 19. /resume — open sessions sidebar (always opens, never closes)
  // Mirrors ZSB's Resume button: opens the sidebar so operator can pick
  // a session to resume. Force-open semantics so the operator never
  // closes the sidebar by accident when intending to resume.
  useCommandAction({
    id: "terminal.resume",
    slash: "/resume",
    label: "Resume a previous Claude Code session",
    description: "Open the sessions sidebar (always opens, never closes).",
    paramSchema: SCHEMA.empty,
    patterns: [/^resume$/i],
    handler: async (): Promise<CommandResult<EffectReport>> => {
      // Force-open, so the honest report is whether it was already open.
      const wasOpen = workflowGen.showSidebar;
      workflowGen.setShowSidebar(true);
      return ok(stateEffect("opened", "the sessions sidebar", !wasOpen));
    },
  });

  // 19b. /sessions.find — open the session search palette (Chrome's tab
  // search; plan 2026-10-13-session-manager-chrome-style-tab-organization-
  // and-operator-search, Phase 4). Same store Ctrl+Shift+Space toggles; the
  // store knows whether a palette is mounted, so a missing one is reported
  // rather than claimed opened.
  useCommandAction({
    id: "terminal.sessions-find",
    slash: "/sessions.find",
    aliases: ["/find-session"],
    label: "Find a session",
    description:
      "Open the session search palette over live, previous and recently-closed sessions, " +
      "including transcript text. Same as Ctrl+Shift+Space.",
    paramSchema: SCHEMA.empty,
    patterns: [/^find\s+session$/i, /^search\s+sessions$/i],
    handler: async (): Promise<CommandResult<EffectReport>> => {
      const wasOpen = sessionSearchPaletteStore.isOpen();
      if (!requestSessionSearchOpen()) {
        return fail(
          "no-palette",
          "The session search palette is not mounted — open the Terminal view first.",
        );
      }
      return ok(stateEffect("opened", "the session search palette", !wasOpen));
    },
  });

  // 20. /findings — toggle findings decisions panel
  useCommandAction({
    id: "terminal.toggle-findings",
    slash: "/findings",
    aliases: ["/toggle-findings"],
    label: "Toggle findings panel",
    description:
      "Show/hide the findings decisions panel in the right sidebar (drift / quality / regression findings from the active session).",
    paramSchema: SCHEMA.empty,
    patterns: [/^findings$/i, /^toggle\s+findings$/i],
    handler: async (): Promise<CommandResult<EffectReport>> => {
      const wasOpen = workflowGen.rightPanelMode === "findings";
      findingsActions.handleToggleFindings();
      return ok(stateEffect(wasOpen ? "closed" : "opened", "the findings panel", true));
    },
  });

  // 21. /file-ownership — toggle file-ownership heatmap panel
  useCommandAction({
    id: "terminal.toggle-file-ownership",
    slash: "/file-ownership",
    aliases: ["/files", "/toggle-file-ownership"],
    label: "Toggle file-ownership heatmap",
    description:
      "Show/hide the file-ownership heatmap (recent session-touched files) in the right sidebar.",
    paramSchema: SCHEMA.empty,
    patterns: [/^file[- ]ownership$/i, /^files$/i],
    handler: async (): Promise<CommandResult<EffectReport>> => {
      const wasOpen = workflowGen.rightPanelMode === "file-ownership";
      workflowGen.setRightPanelMode((prev) =>
        prev === "file-ownership" ? null : "file-ownership",
      );
      return ok(stateEffect(wasOpen ? "closed" : "opened", "the file-ownership heatmap", true));
    },
  });

  // 22. /desktop-notify — toggle native desktop notifications
  // Mirrors ZSB's onToggleDesktopNotify: flips the boolean AND persists
  // to instanceStorage so the choice survives reload (same key the
  // existing button uses).
  useCommandAction({
    id: "terminal.toggle-desktop-notify",
    slash: "/desktop-notify",
    aliases: ["/notifications", "/toggle-notifications"],
    label: "Toggle desktop notifications",
    description:
      "Show/hide native desktop notifications when sessions enter needs-input or error states.",
    paramSchema: SCHEMA.empty,
    patterns: [/^desktop[- ]notify$/i, /^notifications$/i],
    handler: async (): Promise<CommandResult<EffectReport>> => {
      const wasOn = transitionEffects.desktopNotify;
      transitionEffects.setDesktopNotify((prev: boolean) => {
        const next = !prev;
        instanceStorage.setItem("zone-desktop-notify", String(next));
        return next;
      });
      return ok(stateEffect(wasOn ? "disabled" : "enabled", "desktop notifications", true));
    },
  });

  // 23. /plan-refresh — reload the workspace's plan file from disk
  useCommandAction({
    id: "terminal.plan-refresh",
    slash: "/plan-refresh",
    aliases: ["/refresh-plan"],
    label: "Refresh plan file",
    description:
      "Reload the workspace's PLAN*.md / TODO*.md file from disk. Useful after editing the plan in another editor while the runner is open.",
    paramSchema: SCHEMA.empty,
    patterns: [/^plan[- ]refresh$/i, /^refresh\s+plan$/i],
    handler: async (): Promise<CommandResult<EffectReport>> => {
      // `loadPlanContent` swallowed every failure -- a backend error, and a
      // workspace with no PLAN*.md at all, both left the check-mark in place.
      // It now reports what it found.
      const found = await workflowGen.loadPlanContent();
      if (found.error) return fail("plan-load-failed", found.error);
      if (!found.filename) {
        return ok(
          effect("reloaded", "plan file", 0, {
            detail: "no PLAN*.md / TODO*.md in the workspace",
          }),
        );
      }
      return ok(effect("reloaded", "plan file", 1, { detail: found.filename }));
    },
  });

  // 24. /auto-approve — manage the auto-approve regex pattern list
  // Patterns are regex-matched against the last output of a session
  // entering needs-input; matching patterns auto-send "y\r" without
  // requiring operator confirmation. Useful for headless polling
  // workflows where "Do you want to proceed?" prompts are routine.
  // Subcommands: add <pattern>, list, clear, remove <pattern>.
  useCommandAction({
    id: "terminal.auto-approve",
    slash: "/auto-approve",
    label: "Manage auto-approve patterns",
    description:
      "Sub-commands: /auto-approve add <regex>, /auto-approve list, " +
      "/auto-approve clear, /auto-approve remove <regex>. Patterns are " +
      "regex-matched against last-output on needs-input; matches auto-send 'y'.",
    paramSchema: {
      action: 'string — "add" | "list" | "clear" | "remove"',
      pattern: "string (regex; required for add and remove)",
    },
    patterns: [
      /^auto-approve\s+(?<action>add|remove)\s+(?<pattern>.+)$/i,
      /^auto-approve\s+(?<action>list|clear)$/i,
    ],
    handler: async (args: Record<string, unknown>): Promise<CommandResult<EffectReport>> => {
      // D13 — a bare `/auto-approve` used to report `unknown action ""`,
      // which describes an argument the operator supplied as empty. They
      // supplied nothing. `resolveText` is the three-state read that tells
      // the two apart, and both arms want the same line here: absent and
      // supplied-but-empty (`/auto-approve ""`, `/auto-approve " "`) are
      // equally "you have not named a sub-command yet". Same shape as bare
      // `/focus`, `/layout`, `/select-by-state` and `/analyze`.
      const actionRead = resolveText(args, "action", { required: true });
      if ("ok" in actionRead) {
        return fail("invalid-args", "action is required (add, remove, list, clear)");
      }
      const action = actionRead.text.toLowerCase();
      const pattern = textArg(args, "pattern");
      const current = transitionEffects.autoApprovePatterns ?? [];
      // Every arm below derives from a LIST DIFF against the observed current
      // patterns, not from `setAutoApprovePatterns` having been called. An
      // auto-approve rule answers `y` on the operator's behalf, so "is one
      // armed" is the one thing this command must never be vague about.
      if (action === "list") {
        return ok(
          effect("listed", "auto-approve pattern", current.length, {
            detail: current.length > 0 ? current.join(", ") : undefined,
          }),
        );
      }
      if (action === "clear") {
        transitionEffects.setAutoApprovePatterns([]);
        return ok(effect("cleared", "auto-approve pattern", current.length));
      }
      if (action === "add") {
        if (!pattern) return fail("invalid-args", "pattern required for add");
        // Re-adding a pattern that is already armed changes nothing. It used
        // to render the same success as arming a new one.
        const already = current.includes(pattern);
        const next = already ? current : [...current, pattern];
        transitionEffects.setAutoApprovePatterns(next);
        return ok(
          effect("added", "auto-approve pattern", already ? 0 : 1, {
            detail: already ? `"${pattern}" was already armed` : `"${pattern}"`,
          }),
        );
      }
      if (action === "remove") {
        if (!pattern) return fail("invalid-args", "pattern required for remove");
        // D5 — the exact-equality filter has no membership guard, so
        // removing a pattern that was never in the list rendered `✓` and
        // told the operator a LIVE auto-approve rule was gone. An
        // auto-approve rule answers `y` on the operator's behalf; being
        // wrong about whether one is armed is the worst verdict in this
        // command's surface.
        if (!current.includes(pattern)) {
          return fail("unknown-pattern", `"${pattern}" is not an auto-approve pattern`);
        }
        const next = current.filter((p) => p !== pattern);
        transitionEffects.setAutoApprovePatterns(next);
        return ok(
          effect("removed", "auto-approve pattern", current.length - next.length, {
            detail: `"${pattern}"`,
          }),
        );
      }
      return fail("invalid-args", `unknown action "${action}"`);
    },
  });

  // ── Phase 9f — ZSB middle-group control migration ───────────────────
  // Three actions covering the state-count buttons and tag-filter pills.
  // (Next Action button = already covered by /focus needs-input.)

  // 25. /select-by-state <state> — select all zones in a given session state
  useCommandAction({
    id: "terminal.select-by-state",
    slash: "/select-by-state",
    aliases: ["/select-state"],
    label: "Select zones by state",
    description:
      "Select all zones whose session is in the given state " +
      "(unknown, idle, working, needs-input, completed, error). Same as clicking " +
      "a state-count pill in ZoneStatusBar.",
    paramSchema: {
      state: 'string — one of "unknown", "idle", "working", "needs-input", "completed", "error"',
    },
    patterns: [
      /^select(?:-by-state)?\s+(?<state>unknown|idle|working|needs[-_ ]?input|completed|error)$/i,
    ],
    handler: async (args: Record<string, unknown>): Promise<CommandResult<EffectReport>> => {
      const raw = textArg(args, "state").toLowerCase();
      const state = /^needs[-_ ]?input$/.test(raw) ? "needs-input" : raw;
      const valid = ["unknown", "idle", "working", "needs-input", "completed", "error"];
      if (!valid.includes(state)) {
        return fail("invalid-args", `state must be one of: ${valid.join(", ")}`);
      }
      const zones = new Set<number>();
      for (const [zoneStr, tabId] of Object.entries(zoneLayout.assignments)) {
        if ((sessionStates[tabId] ?? "unknown") === state) {
          zones.add(Number(zoneStr));
        }
      }
      uiDispatch({ type: "SET_SELECTED_ZONES", payload: zones });
      // The count was already computed here and already correct -- it was the
      // RENDERER that threw it away and printed a bare check-mark, so
      // `/select-by-state error` on a grid with no errors read exactly like
      // one that selected five zones. Same number, reported in the shape the
      // status line can render.
      return ok(effect("selected", "zone", zones.size, { detail: state }));
    },
  });

  // 26. /tag <name> — toggle a tag filter on/off
  useCommandAction({
    id: "terminal.tag-toggle",
    slash: "/tag",
    aliases: ["/tag-toggle", "/filter-tag"],
    label: "Toggle tag filter",
    description:
      "Toggle a tag in the active tag-filter set. Same as clicking a tag " +
      "pill in ZoneStatusBar — narrows the visible zones to those matching " +
      "the selected tags.",
    paramSchema: { tag: "string (tag name; case-sensitive match against zone labels)" },
    patterns: [/^tag\s+(?<tag>\S+)$/i, /^filter-tag\s+(?<tag>\S+)$/i],
    handler: async (args: Record<string, unknown>): Promise<CommandResult<EffectReport>> => {
      const tag = textArg(args, "tag").trim();
      if (!tag) return fail("invalid-args", "tag required");
      // Now that `activeTagFilters` actually narrows the grid, a filter on
      // a tag no zone carries dims EVERY zone — so a `✓` for an unknown
      // tag reads as a rendering fault rather than as a typo. Toggling a
      // tag that is already ACTIVE stays legal whatever `allTags` says, so
      // a filter can always be taken back off after its zone was relabelled.
      if (!labelsAndTags.allTags.includes(tag) && !labelsAndTags.activeTagFilters.has(tag)) {
        return fail(
          "unknown-tag",
          labelsAndTags.allTags.length === 0
            ? `no zone carries any tag yet (label a zone first)`
            : `"${tag}" is not a zone tag (have: ${labelsAndTags.allTags.join(", ")})`,
        );
      }
      // Observed pre-state: which WAY the filter went is the whole verdict
      // here, because both directions are legal and the grid looks very
      // different afterwards.
      const wasActive = labelsAndTags.activeTagFilters.has(tag);
      labelsAndTags.setActiveTagFilters((prev) => {
        const next = new Set(prev);
        if (next.has(tag)) next.delete(tag);
        else next.add(tag);
        return next;
      });
      return ok(stateEffect(wasActive ? "cleared" : "applied", `tag filter "${tag}"`, true));
    },
  });

  // 27. /tag-clear — clear all tag filters
  useCommandAction({
    id: "terminal.tag-clear",
    slash: "/tag-clear",
    aliases: ["/tags-clear", "/clear-tags"],
    label: "Clear tag filters",
    description:
      "Clear all active tag filters. Same as clicking the 'All' pill in " +
      "ZoneStatusBar when one or more tag filters are active.",
    paramSchema: SCHEMA.empty,
    patterns: [/^tag-clear$/i, /^tags?-clear$/i, /^clear-tags?$/i],
    handler: async (): Promise<CommandResult<EffectReport>> => {
      // The named no-op from `handlers.test.ts`: clearing an ALREADY-empty
      // filter set called the setter and reported the same success as
      // clearing three live filters. Legitimately a no-op rather than an
      // error -- so it reports zero and the status line renders it neutrally.
      const cleared = labelsAndTags.activeTagFilters.size;
      labelsAndTags.setActiveTagFilters(new Set());
      return ok(effect("cleared", "tag filter", cleared));
    },
  });

  // ── Phase 9e — workflow + analysis + plan-build actions ─────────────
  // Five actions covering the ZSB workflow-generation, Analyze dropdown,
  // and plan-build button cluster. All wrap existing onClick closures —
  // no semantic change, just registry surface.

  // 28. /generate — generate workflow from latest Claude Code session
  useCommandAction({
    id: "terminal.generate-workflow",
    slash: "/generate",
    aliases: ["/generate-workflow"],
    label: "Generate workflow",
    // Runs a model over a whole Claude Code session transcript.
    costly: true,
    description:
      "Generate a workflow from the latest Claude Code session in the active " +
      "terminal. Same as the Generate button in ZoneStatusBar.",
    paramSchema: SCHEMA.empty,
    patterns: [/^generate(?:\s+workflow)?$/i],
    handler: async (): Promise<CommandResult<{ sessionId: string }>> => {
      // Surface the real verdict. The underlying call has two failure
      // arms (no Claude Code session for this project, detection threw)
      // that used to be swallowed behind an unconditional ok().
      const outcome = await workflowGen.handleGenerateFromLatestSession();
      if (!outcome.ok) return fail(outcome.code, outcome.message);
      return ok({ sessionId: outcome.sessionId });
    },
  });

  // 29. /save-workflow — save the most recently generated workflow
  useCommandAction({
    id: "terminal.save-workflow",
    slash: "/save-workflow",
    aliases: ["/save"],
    label: "Save generated workflow",
    description:
      "Save the most recently generated workflow to the library. Requires " +
      "a workflow to have been generated first (via /generate). Same as the " +
      "Save button in ZoneStatusBar.",
    paramSchema: SCHEMA.empty,
    patterns: [/^save(?:\s+workflow)?$/i],
    handler: async (): Promise<CommandResult> => {
      if (!workflowGen.generatedWorkflow) {
        return fail("no-workflow", "generate a workflow first via /generate");
      }
      await workflowGen.handleSaveWorkflow();
      return ok();
    },
  });

  // 30. /analyze <type> — run a Claude analysis on terminal output
  useCommandAction({
    id: "terminal.analyze",
    slash: "/analyze",
    label: "Analyze terminal output",
    // Every `type` fans out to a metered Claude analysis.
    costly: true,
    description:
      "Run a Claude analysis: session-summary, architecture, change-impact, " +
      "progress, cross-tab, page-architecture. Same as picking an option in " +
      "ZoneStatusBar's Analyze dropdown.",
    paramSchema: {
      type: 'string — one of "session-summary", "architecture", "change-impact", "progress", "cross-tab", "page-architecture"',
    },
    patterns: [
      /^analyze\s+(?<type>session-summary|architecture|change-impact|progress|cross-tab|page-architecture)$/i,
    ],
    handler: async (args: Record<string, unknown>): Promise<CommandResult<EffectReport>> => {
      const raw = textArg(args, "type").toLowerCase();
      const valid = [
        "session-summary",
        "architecture",
        "change-impact",
        "progress",
        "cross-tab",
        "page-architecture",
      ] as const;
      if (!(valid as readonly string[]).includes(raw)) {
        return fail("invalid-args", `type must be one of: ${valid.join(", ")}`);
      }
      // AWAITED, and its outcome read. This is a COSTLY action: every type
      // fans out to a metered Claude call, and `handleAnalyze` swallowed both
      // of its failure arms into React state the handler could not see -- so
      // an analysis that came back empty, or errored, still rendered success.
      const outcome = await analysis.handleAnalyze(raw as (typeof valid)[number]);
      if (outcome && !outcome.ok) return fail("analysis-failed", outcome.message);
      return ok(effect("produced", "analysis panel", outcome?.panels ?? 0, { detail: raw }));
    },
  });

  // 31. /plan-implement — build the plan-implementation workflow
  useCommandAction({
    id: "terminal.plan-implement",
    slash: "/plan-implement",
    aliases: ["/implement"],
    label: "Build plan implementation workflow",
    // Builds implement + review + next-steps AI steps for EVERY phase of the
    // loaded plan — the largest single unit of metered work this page starts.
    // `/plan-verify` is deliberately NOT marked: it is the lighter
    // verification-only loop, and the two must not be flattened into one
    // judgement just because they sit next to each other.
    costly: true,
    description:
      "Build a plan-implementation workflow from the loaded plan file " +
      "(implement + review + next-steps per phase). Requires a PLAN*.md / " +
      "TODO*.md file in the workspace. Same as the Implement button in " +
      "ZoneStatusBar.",
    paramSchema: SCHEMA.empty,
    patterns: [/^plan-implement$/i, /^implement$/i],
    handler: async (): Promise<CommandResult> => {
      if (!workflowGen.planFileName) {
        return fail("no-plan", "no PLAN*.md / TODO*.md file detected in workspace");
      }
      await workflowGen.handleBuildPlanImplementationFromFile();
      return ok();
    },
  });

  // 32. /plan-verify — build the plan-verification workflow
  useCommandAction({
    id: "terminal.plan-verify",
    slash: "/plan-verify",
    aliases: ["/verify"],
    label: "Build plan verification workflow",
    description:
      "Build a plan workflow with the verification-only loop (lighter, no " +
      "review/next-steps). Requires a PLAN*.md / TODO*.md file in the " +
      "workspace. Same as the Verify button in ZoneStatusBar.",
    paramSchema: SCHEMA.empty,
    patterns: [/^plan-verify$/i, /^verify$/i],
    handler: async (): Promise<CommandResult> => {
      if (!workflowGen.planFileName) {
        return fail("no-plan", "no PLAN*.md / TODO*.md file detected in workspace");
      }
      await workflowGen.handleBuildPlanFromFile();
      return ok();
    },
  });

  // 33. /doc-finder — open the doc-picker modal
  useCommandAction({
    id: "terminal.doc-finder",
    slash: "/doc-finder",
    aliases: ["/doc", "/docs"],
    label: "Open doc-finder",
    description:
      "Open the doc-picker modal to load a documentation file into a zone. " +
      "Same as the Doc button in ZoneStatusBar.",
    paramSchema: SCHEMA.empty,
    patterns: [/^docs?$/i, /^doc-finder$/i],
    handler: async (): Promise<CommandResult<EffectReport>> => {
      return ok(stateEffect("opened", "the doc finder", ctx.openDocFinder().changed));
    },
  });

  // 33b. /prompt — open the prompt-library modal (coord-backed, versioned
  // prompt templates; plan 2026-07-24-terminal-prompt-library-command).
  // Individual prompts also self-register as dynamic `/<slug>` actions via
  // `usePromptLibraryCommands`.
  useCommandAction({
    id: "terminal.prompt",
    slash: "/prompt",
    aliases: ["/prompts"],
    label: "Open prompt library",
    description:
      "Browse the curated prompt library (authored and versioned on the web). " +
      "Pick a prompt, fill its parameters, then start a new AI session with it, " +
      "insert it into an open session, or copy it.",
    paramSchema: SCHEMA.empty,
    patterns: [/^prompts?$/i, /^prompt[- ]library$/i],
    handler: async (): Promise<CommandResult<EffectReport>> => {
      return ok(stateEffect("opened", "the prompt library", ctx.openPromptModal().changed));
    },
  });

  // 34. /metrics — pop the session-metrics result card (same data the
  // ZoneStatusBar chart-icon MetricsPopover shows).
  useCommandAction({
    id: "terminal.metrics",
    slash: "/metrics",
    aliases: ["/stats"],
    label: "Show session metrics",
    description:
      "Show session metrics (approvals, rejections, broadcasts, state breakdown, " +
      "time-in-state, top keywords). Same as the chart icon in ZoneStatusBar.",
    paramSchema: SCHEMA.empty,
    patterns: [/^(?:metrics|stats)$/i],
    handler: async (): Promise<CommandResult<EffectReport>> => {
      // `showCard` stays void on purpose (see `TerminalCommandsContext`), so
      // the verdict comes from the SPEC this handler built instead: a card
      // with no rows is a card with nothing in it, and that is what the
      // operator needs to know.
      const spec = buildMetricsCardSpec({
        metrics: metricsRef.current,
        sessionStates,
        tabs,
        autoApproveCount: transitionEffects.autoApproveCount ?? 0,
        autoRestartCount: transitionEffects.autoRestartCount ?? 0,
        stateTimeAccum: stateTimeAccumRef.current,
        // Read the hot maps lazily at command time — subscribing would
        // re-register every command action on each output frame.
        lastOutputLines: getTerminalHotStore(pageId).getField("lastOutputLines"),
        assignments: zoneLayout.assignments,
        zoneLabels: labelsAndTags.zoneLabels,
        stateDurations: getTerminalHotStore(pageId).getField("stateDurations"),
      });
      ctx.showCard(spec);
      return ok(effect("showed", "metric", countCardRows(spec)));
    },
  });

  // 35. /history — pop the event-history result card (same data the
  // ZoneStatusBar clock-icon HistoryPopover shows).
  useCommandAction({
    id: "terminal.history",
    slash: "/history",
    aliases: ["/events"],
    label: "Show event history",
    description:
      "Show recent event history (state transitions, etc.). " +
      "Same as the clock icon in ZoneStatusBar.",
    paramSchema: SCHEMA.empty,
    patterns: [/^(?:history|events)$/i],
    handler: async (): Promise<CommandResult<EffectReport>> => {
      // Same shape as `/metrics`: an empty event history used to render the
      // identical success as a page with forty transitions on it.
      const spec = buildHistoryCardSpec(eventHistory ?? []);
      ctx.showCard(spec);
      return ok(effect("showed", "event", countCardRows(spec)));
    },
  });

  // 36. /copy-names — copy the roster's UNFINISHED sessions + resume lines
  //
  // Written for the rebuild loop: write the sessions down, rebuild the runner,
  // resume them — and for pasting the list into notes or onto another machine.
  //
  // Source: the session ledger's CURRENT roster (`session_ledger_report`,
  // plan `2026-10-04-runner-session-roster-restore-picker` Phase 5) — the same
  // roster a restart restores from, so this list is what would come back.
  // Finished sessions are skipped (a restart does not bring them back), every
  // name is THE display-name rule, and every line is the shared
  // `session_ledger::resume_command_for` — `cd` + `CLAUDE_CONFIG_DIR`, omitted
  // rather than guessed when the account or the directory is unknown.
  //
  // It replaced Claude Code's own live-process registry, which covered only
  // running processes (a session whose PTY had already exited during a
  // graceful stop was missing) and could not see the finished marker.
  useCommandAction({
    id: "terminal.copy-names",
    slash: "/copy-names",
    aliases: ["/copy-sessions", "/session-names"],
    label: "Copy unfinished sessions + resume commands",
    description:
      "Copy every UNFINISHED session on the runner's roster — the sessions a " +
      "restart would bring back — with its name and its ready-to-run " +
      "`cd … && CLAUDE_CONFIG_DIR=… claude --resume <id>` line, grouped by " +
      "account. Finished sessions are skipped.",
    paramSchema: SCHEMA.empty,
    patterns: [/^copy[- ]names$/i, /^copy[- ]sessions$/i, /^session[- ]names$/i],
    handler: async (): Promise<CommandResult<{ count: number }>> => {
      let roster: LedgerEntry[];
      try {
        const report = await getSessionLedgerReport();
        // A shape surprise is a failed read, never "no sessions".
        if (!Array.isArray(report?.current?.sessions)) {
          return fail("list-failed", "the session roster came back in an unrecognized shape");
        }
        roster = report.current.sessions;
      } catch {
        return fail("list-failed", "could not read the session roster");
      }
      const unfinished = roster.filter((e) => !e.finished);
      const skipped = roster.length - unfinished.length;
      if (unfinished.length === 0) {
        return fail(
          "no-sessions",
          skipped > 0
            ? `all ${skipped} session${skipped === 1 ? " on the roster is" : "s on the roster are"} marked finished`
            : "no sessions on the runner's roster",
        );
      }

      // Group by account, so each block reads as one account's sessions. Every
      // line names its account by `CLAUDE_CONFIG_DIR`, so each stays runnable
      // on its own.
      const byAccount = new Map<string, LedgerEntry[]>();
      for (const e of unfinished) {
        const label = e.accountLabel?.trim() || "account unknown";
        byAccount.set(label, [...(byAccount.get(label) ?? []), e]);
      }

      const lines: string[] = [];
      const sections: ResultCardSection[] = [];
      for (const [label, list] of byAccount) {
        lines.push(`# ${label} (${list.length})`);
        sections.push({
          heading: `${label} (${list.length})`,
          rows: list.map((e) => ({
            label: displayNameOf(e),
            value: e.resumeCommand ?? NO_RESUME_LINE,
          })),
        });
        for (const e of list) {
          lines.push(`# ${displayNameOf(e)}`);
          lines.push(e.resumeCommand ?? `# ${NO_RESUME_LINE}`);
        }
        lines.push("");
      }
      if (skipped > 0) {
        lines.push(`# ${skipped} finished session${skipped === 1 ? "" : "s"} skipped`);
      }
      const text = lines.join("\n").trimEnd();

      const copied = await writeClipboard(text);
      const n = unfinished.length;
      ctx.showCard({
        title: `${n} unfinished session${n === 1 ? "" : "s"} ${copied ? "copied" : "gathered"}`,
        subtitle:
          (copied
            ? "Names + resume commands are on your clipboard."
            : "Clipboard write failed — copy them from below.") +
          (skipped > 0 ? ` ${skipped} finished skipped.` : ""),
        sections,
        footer: {
          label: "Copy again",
          onClick: () => {
            void writeClipboard(text);
          },
        },
      });
      return copied ? ok({ count: n }) : fail("clipboard-failed", "clipboard write failed");
    },
  });

  // ── /elevated ────────────────────────────────────────────────────────
  // Opens a separate Administrator PowerShell window through a UAC prompt. It
  // is not a PTY tab (see `open_elevated_terminal`), so there is no tab id to
  // report and nothing to zone-assign.
  useCommandAction({
    id: "terminal.elevated",
    slash: "/elevated",
    aliases: ["/admin"],
    label: "Open elevated terminal",
    description:
      "Open an Administrator PowerShell window (Windows UAC prompt). The window is " +
      "separate from the runner's terminal tabs.",
    paramSchema: SCHEMA.empty,
    patterns: [/^(?:open\s+)?(?:elevated|admin(?:istrator)?)\s+(?:terminal|shell|powershell)$/i],
    // It raises a UAC prompt and leaves an Administrator process the operator
    // has to close by hand — the same spend as `terminal.spawn`. No literal
    // slash collides with its pattern today; declared so a future one can
    // never be silently rerouted into it by a Tier-2 pattern.
    costly: true,
    handler: async (): Promise<CommandResult> => {
      try {
        await invoke("open_elevated_terminal");
      } catch (err) {
        return fail("elevation-failed", describeThrown(err, "could not open elevated terminal"));
      }
      return ok(effect("launched", "elevated terminal", 1));
    },
  });

  // ── Approach-D Conductor (Phase 5) — /orchestrate ───────────────────
  // Registers `/orchestrate <goal>` (or `/orchestrate <recipe-id> <args…>`)
  // as a SINGLE CommandAction via the same useCommandAction path. No
  // resolver/parser change — it surfaces in the palette + CommandBar
  // automatically (registry-driven). Workers spawn into the run's zone grid
  // (page_id = run_id). Kept as its own hook so the recipe seam +
  // conductor-run wiring live in `orchestrateCommand.ts` rather than
  // bloating this file.
  useOrchestrateCommand();

  // Mark unused vars so linters don't trip on the resolver-context
  // signature placeholder (handlers below don't consult `ctx` directly
  // today — Phase 2's CommandBar wires it in for cancellation).
  void setActiveId;
}

/** Re-export so tests + the index barrel can reach a single source. */
export type { ResolverContext } from "./types";
