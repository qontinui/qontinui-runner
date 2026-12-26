import type { FleetSession, FleetSessionsResponse } from "./useFleetSessions";
import {
  FLEET_MAX_LIMIT,
  fleetCursorStalled,
  fleetErrorCode,
  fleetErrorMessage,
  normalizeFleetCursor,
  type FleetErrorCode,
} from "./fleetDiscovery";
import { stampServedTenant } from "./fleetWalker";
import type { RemoteSessionEndOutcome, RemoteSessionEndResult } from "./remoteTabs";
import { describeThrown } from "@/lib/utils";

/**
 * "End on remote" and "Close all finished" — the pure half of plan
 * `2026-09-30-close-remote-sessions-from-the-local-runner`, Phase 5.
 *
 * Everything the UI SAYS about an end lives here so it is testable without a
 * render (the runner's vitest config is `environment: "node"`). The rule the
 * whole module turns on: an outcome the target did not positively report as
 * `ended` is never rendered as ended — `unknown` (a timeout, a transport
 * failure, an unrecognised wire value) stays UNKNOWN, and the row it belongs
 * to stays on screen.
 */

// ---------------------------------------------------------------------------
// UI Bridge ids
// ---------------------------------------------------------------------------

/** The "End on remote session" button in a remote tab's hover cluster. */
export function remoteTabEndId(tabId: string): string {
  return `terminal.remote-end-session-${tabId}`;
}

/** The per-row "End" button in the Fleet picker. */
export function fleetSessionEndId(sessionId: string): string {
  return `terminal.fleet-session-end.${sessionId}`;
}

/** The inline line a Fleet row keeps after an end that did NOT end it. */
export function fleetSessionEndResultId(sessionId: string): string {
  return `terminal.fleet-session-end-result.${sessionId}`;
}

/** The single-session end dialog and its controls (one open at a time). */
export const REMOTE_END_DIALOG_ID = "terminal.remote-end-dialog";
export const REMOTE_END_CONFIRM_ID = "terminal.remote-end-confirm";
export const REMOTE_END_CANCEL_ID = "terminal.remote-end-cancel";
export const REMOTE_END_FORCE_ID = "terminal.remote-end-force";
export const REMOTE_END_FORCE_CONFIRM_ID = "terminal.remote-end-force-confirm";
export const REMOTE_END_RESULT_ID = "terminal.remote-end-result";

/** The bulk action and its dialog. */
export const FLEET_CLOSE_ALL_FINISHED_ID = "terminal.fleet-close-all-finished";
export const FLEET_CLOSE_ALL_FINISHED_DIALOG_ID = "terminal.fleet-close-all-finished-dialog";
export const FLEET_CLOSE_ALL_FINISHED_CONFIRM_ID = "terminal.fleet-close-all-finished-confirm";
export const FLEET_CLOSE_ALL_FINISHED_CANCEL_ID = "terminal.fleet-close-all-finished-cancel";
export const FLEET_CLOSE_ALL_FINISHED_RESULTS_ID = "terminal.fleet-close-all-finished-results";
/** Shown beside the bulk button when the finished read could not be made. */
export const FLEET_FINISHED_UNAVAILABLE_ID = "terminal.fleet-finished-unavailable";
/** The note naming rows hidden because THIS UI saw them end. */
export const FLEET_ENDED_HIDDEN_ID = "terminal.fleet-ended-hidden";

export function fleetCloseAllFinishedResultId(sessionId: string): string {
  return `terminal.fleet-close-all-finished-result.${sessionId}`;
}

// ---------------------------------------------------------------------------
// The finished guard
// ---------------------------------------------------------------------------

/** The value the fleet filter is asked for. */
export const FINISHED_SESSION_STATUS = "finished";

/**
 * True when a row's WORK-axis status means finished.
 *
 * `done` is the legacy spelling coord still stores on older rows, and its
 * `session_status=finished` filter matches both — so both count here.
 *
 * This is ALSO the belt-and-braces guard: an older coord ignores
 * `?session_status=` and serves an unfiltered page, and a bulk end must never
 * be offered for a session that is not finished because of it. Null (unset or
 * degraded) is not finished.
 */
export function isFinishedSessionStatus(v: string | null | undefined): boolean {
  const s = v?.trim().toLowerCase();
  return s === "finished" || s === "done";
}

// ---------------------------------------------------------------------------
// Per-row availability
// ---------------------------------------------------------------------------

export interface EndButtonState {
  disabled: boolean;
  reason: string | null;
}

/**
 * Whether a Fleet row can be ended from here, and why not when it cannot.
 * Same exclusions as attach: this machine's own sessions are local (end them
 * locally), a closed row has nothing to end, and a device id coord could not
 * vouch for cannot be addressed.
 */
export function endButtonState(
  s: Pick<FleetSession, "isCallerDevice" | "closedAt" | "deviceId" | "state">,
  deviceIdentityColumnsPresent: boolean | null | undefined,
): EndButtonState {
  if (s.isCallerDevice) {
    return { disabled: true, reason: "This session runs on this machine — end it locally." };
  }
  if (s.closedAt || s.state?.trim() === "closed") {
    return { disabled: true, reason: "coord already records this session as closed." };
  }
  if (!s.deviceId?.trim()) {
    return {
      disabled: true,
      reason: "coord did not report which device this session runs on — cannot address it.",
    };
  }
  if (deviceIdentityColumnsPresent === false) {
    return {
      disabled: true,
      reason:
        "coord could not read device identity for this read — the device id is unknown, not confirmed.",
    };
  }
  return { disabled: false, reason: null };
}

// ---------------------------------------------------------------------------
// Rendering an outcome
// ---------------------------------------------------------------------------

const KNOWN_OUTCOMES: readonly RemoteSessionEndOutcome[] = [
  "ended",
  "refused",
  "still_running",
  "unknown",
  "not_found",
];

export interface EndResultView {
  /** The outcome as rendered — an unrecognised wire value is `unknown`. */
  outcome: RemoteSessionEndOutcome;
  /** True ONLY for a positive `ended`. */
  isEnded: boolean;
  /** True when this UI may hide the row: it saw it end, or it was already gone. */
  hidesRow: boolean;
  /** True when a "Force end" (a second, explicit confirm) is offered. */
  offerForce: boolean;
  /** Short word for a result list. */
  label: string;
  /** One sentence saying what happened. */
  headline: string;
  /** The target's reason or the transport failure, when there is one. */
  detail: string | null;
  /** Colour class for the label. */
  toneClass: string;
}

function viaSentence(via: string | null): string {
  switch (via) {
    case "graceful":
      return "The session exited on its exit command and the terminal closed.";
    case "no_live_claude":
      return "No session the runner can end was found there — the terminal was closed.";
    case "force":
      return "The terminal was force-closed.";
    default:
      return "The target reported the session ended.";
  }
}

/**
 * Turn a `remote_session_end` result into what the UI shows.
 *
 * `wasForce` suppresses the Force-end offer on a result that already WAS a
 * force — there is no stronger step to offer, and offering the same one again
 * would loop.
 */
export function describeEndResult(r: RemoteSessionEndResult, wasForce = false): EndResultView {
  const outcome: RemoteSessionEndOutcome = KNOWN_OUTCOMES.includes(r.outcome)
    ? r.outcome
    : "unknown";
  const reason = r.reason?.trim() || null;
  switch (outcome) {
    case "ended":
      return {
        outcome,
        isEnded: true,
        hidesRow: true,
        offerForce: false,
        label: "ended",
        headline: viaSentence(r.via),
        detail: null,
        toneClass: "text-[#9ece6a]",
      };
    case "refused":
      if (reason?.startsWith("end_already_running")) {
        // Another end (a tab, a Fleet row, a bulk close, or another device)
        // is already driving this terminal's graceful exit. Not a refusal of
        // the END — the session is mid-exit, so neither Force nor a retry helps
        // until that end settles.
        return {
          outcome,
          isEnded: false,
          hidesRow: false,
          offerForce: false,
          label: "already ending",
          headline: "Another end of this session is already in progress on the remote.",
          detail: reason,
          toneClass: "text-[#e0af68]",
        };
      }
      if (reason?.startsWith("no_close_authority")) {
        return {
          outcome,
          isEnded: false,
          hidesRow: false,
          offerForce: !wasForce,
          label: "refused",
          headline:
            "The session is still running — the remote does not end a running session yet, and " +
            "nothing was typed.",
          detail: reason,
          toneClass: "text-[#e0af68]",
        };
      }
      return {
        outcome,
        isEnded: false,
        hidesRow: false,
        offerForce: !wasForce,
        label: "refused",
        headline: "The remote refused to end the session — it is still running.",
        detail: reason ?? "The target gave no reason.",
        toneClass: "text-[#e0af68]",
      };
    case "still_running":
      return {
        outcome,
        isEnded: false,
        hidesRow: false,
        offerForce: !wasForce,
        label: "still running",
        headline: "The session is still running — it did not exit before the deadline (wedged).",
        detail: reason,
        toneClass: "text-[#e0af68]",
      };
    case "not_found":
      return {
        outcome,
        isEnded: false,
        hidesRow: true,
        offerForce: false,
        label: "already gone",
        headline: "Already gone on the remote — it has no terminal for this session.",
        detail: reason,
        toneClass: "text-[#565f89]",
      };
    case "unknown":
    default:
      return {
        outcome: "unknown",
        isEnded: false,
        hidesRow: false,
        offerForce: false,
        label: "unknown",
        headline:
          "The outcome is unknown — no answer came back, so the session may still be running.",
        detail: reason,
        toneClass: "text-[#f7768e]",
      };
  }
}

/**
 * The result for an invoke that REJECTED instead of answering. The command
 * rejects only for a malformed id, but a rejection of any kind is not evidence
 * the session ended, so it is `unknown` carrying the error.
 */
export function endInvokeFailure(
  err: unknown,
  deviceId: string,
  sessionId: string,
): RemoteSessionEndResult {
  return {
    outcome: "unknown",
    deviceId,
    sessionId,
    terminalId: null,
    via: null,
    reason: describeThrown(err, "the end request failed with no reason given"),
    grantSource: "none",
  };
}

// ---------------------------------------------------------------------------
// Close all finished
// ---------------------------------------------------------------------------

/**
 * The sessions "Close all finished" acts on: REMOTE (not this device's — those
 * are local), finished by the row's OWN status (the client-side guard), not
 * already closed, addressable, and not already seen ending here.
 *
 * "Remote" is decided twice, and both must agree: coord's `isCallerDevice`
 * AND a `deviceId` differing from `callerDeviceId` (the device coord
 * authenticated this runner as). A bulk close that reached one of THIS
 * machine's sessions would end local work through the remote path, so an
 * unknown caller device yields NO candidates rather than a guess — the walk
 * already reports that read as `unavailable`, this is the second lock.
 */
export function closeAllFinishedCandidates(
  sessions: readonly FleetSession[],
  hiddenLocally: ReadonlySet<string>,
  callerDeviceId: string | null | undefined,
): FleetSession[] {
  const caller = callerDeviceId?.trim();
  if (!caller) return [];
  return sessions.filter(
    (s) =>
      !s.isCallerDevice &&
      s.deviceId?.trim() !== caller &&
      isFinishedSessionStatus(s.sessionStatus) &&
      !s.closedAt &&
      s.state?.trim() !== "closed" &&
      !!s.deviceId?.trim() &&
      !hiddenLocally.has(s.sessionId),
  );
}

/** What the finished read came to. */
export type FinishedFleetRead =
  | { kind: "loading" }
  | {
      kind: "ok";
      sessions: FleetSession[];
      capped: boolean;
      pages: number;
      /** The device coord authenticated this runner as — never null on `ok`. */
      callerDeviceId: string;
    }
  | { kind: "unavailable"; message: string }
  | { kind: "error"; message: string; code: FleetErrorCode | null };

/** One page fetch, as the walk needs it — injected so the walk is testable. */
export type FinishedPageFetch = (args: {
  sessionStatus: string;
  limit: number;
  cursor: string | null;
}) => Promise<FleetSessionsResponse>;

/** Why the bulk read is unavailable when coord did not name this runner's device. */
export const CALLER_DEVICE_UNKNOWN_MESSAGE =
  "Close all finished is unavailable: coord did not say which device this runner is, so its " +
  "own sessions cannot be told apart from remote ones.";

/** Why the bulk read is unavailable when coord could not read the device columns. */
export const CALLER_DEVICE_COLUMNS_UNAVAILABLE_MESSAGE =
  "Close all finished is unavailable: coord could not read the device identity columns, so " +
  "this runner's own sessions cannot be told apart from remote ones.";

/** Why the bulk read is unavailable when pages disagree about the caller device. */
export const CALLER_DEVICE_CHANGED_MESSAGE =
  "Close all finished is unavailable: coord named a different caller device part-way through " +
  "the read.";

/** Enough pages to be the whole set on any real tenant, bounded all the same. */
export const FINISHED_WALK_MAX_PAGES = 10;

/**
 * Walk `?session_status=finished` to the end (bounded), keeping only rows the
 * guard says are finished.
 *
 * - A `503 work_axis_columns_absent` / `work_axis_columns_unknown` (coord
 *   could not read, or could not probe, the column) is `unavailable`, never an
 *   empty set: an
 *   empty list would read as "no finished sessions".
 * - A page served with `workAxisColumnsPresent: false` is `unavailable` too —
 *   an older coord that ignored the filter and could not read the column would
 *   otherwise produce a guard-filtered zero with the same false meaning.
 * - A page with no `callerDeviceId` (an operator principal, or a coord that
 *   did not say), with `deviceIdentityColumnsPresent: false`, or whose caller
 *   device disagrees with an earlier page's, is `unavailable`: without a known
 *   caller device and readable device columns this runner cannot tell its own
 *   sessions from remote ones, and the bulk action must never offer a local
 *   session for a remote end.
 * - Hitting the page bound, or a cursor coord hands back unchanged, is
 *   `capped` — the count is then a floor ("N+").
 */
export async function walkFinishedFleetSessions(
  fetchPage: FinishedPageFetch,
  opts: { limit?: number; maxPages?: number } = {},
): Promise<FinishedFleetRead> {
  const limit = opts.limit ?? FLEET_MAX_LIMIT;
  const maxPages = opts.maxPages ?? FINISHED_WALK_MAX_PAGES;
  const byId = new Map<string, FleetSession>();
  let cursor: string | null = null;
  let pages = 0;
  let callerDeviceId: string | null = null;
  for (;;) {
    let page: FleetSessionsResponse;
    try {
      page = await fetchPage({ sessionStatus: FINISHED_SESSION_STATUS, limit, cursor });
    } catch (err) {
      const code = fleetErrorCode(err);
      if (code === "work_axis_columns_absent" || code === "work_axis_columns_unknown") {
        return { kind: "unavailable", message: fleetErrorMessage(code, err) };
      }
      return { kind: "error", message: fleetErrorMessage(code, err), code };
    }
    pages += 1;
    if (page.workAxisColumnsPresent === false) {
      return { kind: "unavailable", message: fleetErrorMessage("work_axis_columns_absent", null) };
    }
    if (page.deviceIdentityColumnsPresent === false) {
      return { kind: "unavailable", message: CALLER_DEVICE_COLUMNS_UNAVAILABLE_MESSAGE };
    }
    const pageCaller = page.callerDeviceId?.trim() || null;
    if (pageCaller === null) {
      return { kind: "unavailable", message: CALLER_DEVICE_UNKNOWN_MESSAGE };
    }
    if (callerDeviceId !== null && callerDeviceId !== pageCaller) {
      return { kind: "unavailable", message: CALLER_DEVICE_CHANGED_MESSAGE };
    }
    callerDeviceId = pageCaller;
    for (const s of page.sessions ?? []) {
      if (isFinishedSessionStatus(s.sessionStatus)) byId.set(s.sessionId, s);
    }
    const next = normalizeFleetCursor(page.nextCursor);
    if (next === null) {
      return { kind: "ok", sessions: [...byId.values()], capped: false, pages, callerDeviceId };
    }
    if (fleetCursorStalled(cursor, next) || pages >= maxPages) {
      return { kind: "ok", sessions: [...byId.values()], capped: true, pages, callerDeviceId };
    }
    cursor = next;
  }
}

/**
 * {@link walkFinishedFleetSessions} once per tenant the Fleet view reads, merged.
 *
 * coord's route takes no tenant argument: "read tenant X" is "present tenant
 * X's credential", so a view over several tenants is several independent walks
 * (plan `2026-09-29-fleet-view-reads-one-unchosen-tenant…`). Each row is
 * stamped with `mintTenantId`, the tenant its end mints under — a session in
 * another tenant is a 404 to the wrong credential.
 *
 * - One tenant is exactly the single walk.
 * - Several: every `ok` read contributes its rows. A tenant that could not be
 *   read makes the result `capped` (the count becomes a floor, "N+") rather
 *   than being dropped silently; with NO `ok` read the first failure is
 *   returned as is.
 * - Two `ok` reads naming different caller devices make the whole read
 *   `unavailable`: the caller device is how a local session is told from a
 *   remote one, and a disagreement leaves that unknown.
 */
export async function walkFinishedAcrossTenants(
  tenants: readonly (string | null)[],
  fetchPage: (
    tenant: string | null,
    args: { sessionStatus: string; limit: number; cursor: string | null },
  ) => Promise<FleetSessionsResponse>,
  opts: { limit?: number; maxPages?: number } = {},
): Promise<FinishedFleetRead> {
  const walkSet = tenants.length > 0 ? tenants : [null];
  const reads = await Promise.all(
    walkSet.map((tenant) =>
      walkFinishedFleetSessions(
        async (args) => stampServedTenant(await fetchPage(tenant, args), tenant),
        opts,
      ),
    ),
  );
  const oks = reads.flatMap((r) => (r.kind === "ok" ? [r] : []));
  if (oks.length === 0) return reads[0];
  const callerDeviceId = oks[0].callerDeviceId;
  if (oks.some((r) => r.callerDeviceId !== callerDeviceId)) {
    return { kind: "unavailable", message: CALLER_DEVICE_CHANGED_MESSAGE };
  }
  const byId = new Map<string, FleetSession>();
  for (const r of oks) for (const sess of r.sessions) byId.set(sess.sessionId, sess);
  return {
    kind: "ok",
    sessions: [...byId.values()],
    capped: oks.some((r) => r.capped) || oks.length < reads.length,
    pages: oks.reduce((n, r) => n + r.pages, 0),
    callerDeviceId,
  };
}

/**
 * The bulk button's label. Only an `ok` read yields a number; a failed or
 * unavailable read says so rather than showing 0.
 */
export function closeAllFinishedLabel(read: FinishedFleetRead, candidates: number): string {
  switch (read.kind) {
    case "loading":
      return "Close all finished (…)";
    case "unavailable":
      return "Close all finished (unavailable)";
    case "error":
      return "Close all finished (?)";
    case "ok":
      return `Close all finished (${candidates}${read.capped ? "+" : ""})`;
  }
}

/** The bulk button's tooltip — WHY it is disabled, or what it will do. */
export function closeAllFinishedTitle(read: FinishedFleetRead, candidates: number): string {
  switch (read.kind) {
    case "loading":
      return "Reading which remote sessions are finished…";
    case "unavailable":
    case "error":
      return read.message;
    case "ok":
      if (candidates === 0) return "No remote session is marked finished.";
      return (
        `End ${candidates}${read.capped ? "+" : ""} finished session(s) on other devices. ` +
        "One that is still running is refused for now and left running; a terminal with no " +
        "session the runner can end is closed." +
        (read.capped ? " More finished sessions exist than one read covers." : "")
      );
  }
}

// ---------------------------------------------------------------------------
// Bounded concurrency
// ---------------------------------------------------------------------------

/** Bulk end concurrency — bounded so per-session grant mints do not hit coord's rate limits. */
export const CLOSE_ALL_FINISHED_CONCURRENCY = 3;

/**
 * Run `fn` over `items` with at most `limit` in flight, calling `onResult` as
 * each settles. `fn` must not reject (wrap it) — a rejection is reported as
 * whatever the caller's wrapper makes of it, never dropped.
 */
export async function runBounded<T, R>(
  items: readonly T[],
  limit: number,
  fn: (item: T) => Promise<R>,
  onResult: (item: T, result: R) => void,
): Promise<void> {
  let next = 0;
  const worker = async () => {
    while (next < items.length) {
      const item = items[next++];
      onResult(item, await fn(item));
    }
  };
  const n = Math.max(1, Math.min(limit, items.length));
  await Promise.all(Array.from({ length: n }, worker));
}

/** The note beside a list with rows hidden because this UI saw them end. */
export function endedHiddenMessage(count: number): string | null {
  if (count <= 0) return null;
  return (
    `${count} session${count === 1 ? "" : "s"} ended from here ${count === 1 ? "is" : "are"} ` +
    "hidden. coord learns a device's close late, so the fleet list may still show " +
    `${count === 1 ? "it" : "them"} until it catches up.`
  );
}
