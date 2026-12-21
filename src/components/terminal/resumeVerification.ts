/**
 * Resume-landed verification for the registry-driven boot restore — Phase 3 of
 * `2026-06-12-runner-session-registry-and-restore-hardening` (issue #548).
 *
 * The boot restore types `claude --resume <id>` into a freshly-created plain
 * shell and previously walked away. When the command silently never landed
 * (lost keystrokes into a still-initializing ConPTY, a wedged prompt, …) the
 * pane sat as a bare shell while the backend liveness poll eventually flipped
 * the durable record `poll-dead` — destroying the very state a retry needs.
 *
 * This module closes the loop: after typing the resume command we poll the
 * runner's scrollback ring (the raw PTY byte history, read through
 * `readLocalScrollbackRing`) for the Claude UI handshake. On failure we retype
 * the same command ONCE; on persistent failure the tab is parked in an explicit
 * "resume failed — retry" state (see `runVerifiedResume` in
 * `useTerminalInitialization.ts`) instead of pretending the resume worked.
 */

import { invoke } from "@tauri-apps/api/core";
import { instanceStorage } from "@/lib/instance-storage";
import { readLocalScrollbackRing } from "./backends/localScrollbackRing";
import {
  CLAUDE_HANDSHAKE_REGEXES,
  CLAUDE_TITLE_REGEXES,
  CLAUDE_RESUME_FAILURE_REGEXES,
  type HandshakePatterns,
} from "./providerAdapter";
import { writeWhenReady, type TerminalRefsMap } from "./writeWhenReady";
import { TERMINAL_EXITED, type TerminalWriteResult } from "./terminalWriteResult";

// ---------------------------------------------------------------------------
// "Resume from summary?" picker policy (#548 item 3)
// ---------------------------------------------------------------------------

/**
 * What an unattended resume should do when the Claude CLI offers the
 * resume-size picker for a large session:
 *
 * - `"full"` (DEFAULT): resume the full conversation as-is. Context loss is
 *   silent and unrecoverable; token cost is visible and the operator can
 *   `/compact` afterwards. NEVER default to "summary".
 * - `"summary"`: opt-in for cost-sensitive setups — accept the CLI's
 *   "Resume from summary (recommended)" option.
 *
 * Stored under the instance-scoped `resume-summary-policy` key (Settings →
 * Advanced). Any value other than the literal `"summary"` resolves to
 * `"full"`.
 */
export type ResumeSummaryPolicy = "full" | "summary";

export function getResumeSummaryPolicy(): ResumeSummaryPolicy {
  try {
    return instanceStorage.getItem("resume-summary-policy") === "summary" ? "summary" : "full";
  } catch {
    return "full";
  }
}

/**
 * Picker frames from Claude Code's resume-size prompt (verified against the
 * v2.1.175 CLI bundle: options are "Resume from summary (recommended)",
 * "Resume full session as-is", "Don't ask me again"). Matched against
 * ANSI-stripped text.
 */
const RESUME_PICKER_PATTERNS: RegExp[] = [/Resume from summary/i, /Resume full session as-is/i];

/** True when the pane is showing the CLI's resume-size picker. */
export function detectResumePicker(text: string): boolean {
  const stripped = stripAnsi(text);
  return RESUME_PICKER_PATTERNS.some((p) => p.test(stripped));
}

/**
 * Keystrokes that answer the picker for a policy. The CLI's select lists
 * accept number-key selection; option order in v2.1.175 is
 * 1) summary (recommended), 2) full as-is, 3) don't ask again. The trailing
 * Enter is harmless if the digit already submitted (it lands on the now-open
 * Claude input as an empty submit).
 */
export function buildPickerAnswer(policy: ResumeSummaryPolicy): string {
  return policy === "summary" ? "1\r" : "2\r";
}

/**
 * Strip ANSI escape sequences so patterns match rendered text.
 *
 * Used for the FAILURE and PICKER phrases. Cursor motion is deleted, so text
 * that Claude Code v2 draws with cursor moves collapses (`No\x1b[1Cconversation`
 * becomes `Noconversation`). That is deliberate: those checks run over the
 * whole tail, and a resumed conversation that merely MENTIONS "No conversation
 * found" or "Resume full session as-is" must not fail the resume or trigger
 * the picker answer. The success markers use {@link renderAnsi} instead.
 */
export function stripAnsi(text: string): string {
  // eslint-disable-next-line no-control-regex
  return text.replace(/\x1b\[[0-9;?]*[a-zA-Z]/g, "").replace(/\x1b\][^\x07]*(?:\x07|\x1b\\)/g, "");
}

/**
 * Render ANSI output to approximate screen text, for the SUCCESS markers only.
 *
 * Claude Code v2 paints its TUI with cursor addressing. The gaps between words
 * are often cursor moves rather than spaces (`Claude\x1b[1CCode`), and the `❯`
 * prompt sits one cursor-down below its `────` rule. Deleting those moves (as
 * {@link stripAnsi} does) glues the words together, so a marker cannot match a
 * pane that plainly shows it. Here, horizontal moves become spaces and
 * vertical moves become newlines. Column positions are approximate, which is
 * enough for a marker match.
 */
export function renderAnsi(text: string): string {
  /* eslint-disable no-control-regex */
  return (
    text
      // OSC and DCS strings: window titles, shell-integration marks, device
      // control. Titles are read separately by `lastOscTitle`.
      .replace(/\x1b\][^\x07]*?(?:\x07|\x1b\\)/g, "")
      .replace(/\x1bP[^\x1b]*\x1b\\/g, "")
      // Cursor forward (CUF) → that many spaces; column absolute (CHA) → one.
      .replace(/\x1b\[(\d*)C/g, (_m, n: string) => " ".repeat(Math.min(Number(n || "1"), 256)))
      .replace(/\x1b\[\d*G/g, " ")
      // Vertical moves and absolute positioning (CUU, CUD, CNL, CPL, CUP, HVP,
      // VPA) → a new line.
      .replace(/\x1b\[[\d;]*[ABEFHfd]/g, "\n")
      // Every other CSI, including private-parameter forms such as `ESC[>0q`.
      .replace(/\x1b\[[0-?]*[ -/]*[@-~]/g, "")
      // Charset designation (`ESC(B`), two-byte escapes (`ESC7`, `ESC M`, …)
      // and the shift-in/shift-out controls.
      .replace(/\x1b[()][0-9A-Za-z]/g, "")
      .replace(/\x1b[0-9=>MDEc]/g, "")
      .replace(/[\x0e\x0f]/g, "")
  );
  /* eslint-enable no-control-regex */
}

/**
 * The CURRENT window title: the last OSC 0 / OSC 2 title in `text`, or
 * `undefined` when there is none. Claude Code titles its window
 * `✳ Claude Code` at launch, before it paints anything else, and resets the
 * title to empty on exit. Only the last title counts, so a pane that has fallen
 * back to a shell is not verified by a title an earlier Claude set.
 */
export function lastOscTitle(text: string): string | undefined {
  // eslint-disable-next-line no-control-regex
  const titleOsc = /\x1b\][02];([^\x07\x1b]*)(?:\x07|\x1b\\)/g;
  return Array.from(text.matchAll(titleOsc), (m) => m[1]).at(-1);
}

/**
 * True when the pane's recent output shows a definitive resume FAILURE
 * (unknown session id / fell through to the session picker). Checked before
 * {@link detectClaudeHandshake} — failure frames are themselves provider UI.
 *
 * Matches the UNION of the descriptor's `failure` substrings and its
 * `failurePatterns` regexes; with no descriptor it falls back to Claude's own
 * regex set. See {@link HandshakePatterns} for why the union (and not the
 * former `if (patterns) return substringsOnly`) is the correct shape: the
 * boot-restore path always supplies a descriptor, so an either/or made every
 * regex marker dead in production.
 */
export function detectResumeFailure(text: string, patterns?: HandshakePatterns): boolean {
  const stripped = stripAnsi(text);
  if (patterns) {
    return (
      matchSubstrings(stripped, patterns.failure) ||
      matchRegexes(stripped, patterns.failurePatterns)
    );
  }
  return matchRegexes(stripped, CLAUDE_RESUME_FAILURE_REGEXES);
}

/**
 * True when the pane's recent output shows the provider's resume handshake.
 * Same union rule as {@link detectResumeFailure}: descriptor substrings ∪
 * descriptor regexes, falling back to Claude's regex set when no descriptor is
 * supplied. The Claude descriptor's regexes carry the input-box frame
 * markers, which no substring can express — a restored pane that has painted
 * only the frame verifies here. Body markers run over {@link renderAnsi}
 * output; title markers run over the pane's current window title
 * ({@link lastOscTitle}) alone.
 */
export function detectClaudeHandshake(text: string, patterns?: HandshakePatterns): boolean {
  const rendered = renderAnsi(text);
  // The current window title is matched only against title patterns: the shell
  // titles the window too, so body markers must never see it.
  const title = lastOscTitle(text);
  const titleMatch = (titlePatterns?: RegExp[]) =>
    title !== undefined && matchRegexes(title, titlePatterns);
  if (patterns) {
    return (
      matchSubstrings(rendered, patterns.success) ||
      matchRegexes(rendered, patterns.successPatterns) ||
      titleMatch(patterns.titlePatterns)
    );
  }
  return matchRegexes(rendered, CLAUDE_HANDSHAKE_REGEXES) || titleMatch(CLAUDE_TITLE_REGEXES);
}

/** Case-insensitive substring match of any pattern in `text`. */
function matchSubstrings(text: string, substrings: string[]): boolean {
  if (substrings.length === 0) return false;
  const lower = text.toLowerCase();
  return substrings.some((s) => s.length > 0 && lower.includes(s.toLowerCase()));
}

/** Regex match of any pattern in `text`. An absent/empty set never matches. */
function matchRegexes(text: string, patterns?: RegExp[]): boolean {
  if (!patterns || patterns.length === 0) return false;
  return patterns.some((p) => p.test(text));
}

/** How many trailing characters of the (decoded) ring to scan per probe. */
const TAIL_SCAN_CHARS = 16_000;

/**
 * Read the tail of a terminal's live scrollback ring as decoded text.
 * Returns `null` when the ring can't be read (terminal gone / IPC failure) —
 * callers treat that as "no evidence yet", never as success.
 *
 * Reads the LOCAL ring module rather than `ITerminalBackend.readScrollbackRing`
 * because this probe holds no backend: it is addressed by tab id from the boot
 * restore (`useTerminalInitialization`), whose `TerminalRefsMap` carries
 * `TerminalInstanceHandle`s only, and the tab may be virtualized away while
 * the poll runs. The injectable `readTail` option is the seam tests use.
 */
export async function readScrollbackTail(tabId: string): Promise<string | null> {
  try {
    const ring = await readLocalScrollbackRing(tabId);
    if (!ring) return null;
    const decoded = new TextDecoder().decode(ring.bytes);
    return decoded.slice(-TAIL_SCAN_CHARS);
  } catch {
    return null;
  }
}

export interface HandshakeWaitOptions {
  /** Total time to wait for the handshake before giving up. */
  timeoutMs?: number;
  /** Poll interval between scrollback probes. */
  intervalMs?: number;
  /** Injectable probe (tests); defaults to {@link readScrollbackTail}. */
  readTail?: (tabId: string) => Promise<string | null>;
  /**
   * Called once per probe with the decoded tail — hook for picker detection
   * (the "Resume from summary?" answerer) without coupling it in here.
   */
  onProbe?: (tail: string) => void;
  /**
   * Per-adapter resume success/failure substrings (Phase 4). When set, the
   * detection uses the provider descriptor's patterns instead of the built-in
   * Claude regex sets — so a Gemini resume verifies against Gemini's banners.
   * Omit to use the Claude default.
   */
  handshakePatterns?: HandshakePatterns;
}

/**
 * Poll the pane's scrollback until the Claude UI handshake appears, a
 * definitive resume failure shows, or the timeout elapses. Resolves
 * `"verified"`, `"failed"` (negative patterns — checked FIRST, since failure
 * frames are themselves Claude UI), or `"timeout"`; never throws.
 */
export async function waitForClaudeHandshake(
  tabId: string,
  options: HandshakeWaitOptions = {},
): Promise<"verified" | "failed" | "timeout"> {
  const {
    timeoutMs = 15_000,
    intervalMs = 1_000,
    readTail = readScrollbackTail,
    onProbe,
    handshakePatterns,
  } = options;
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    const tail = await readTail(tabId);
    if (tail !== null) {
      onProbe?.(tail);
      // Negative evidence wins over positive: an error dialog / session
      // picker renders TUI frames too, so the handshake check alone would
      // false-positive exactly the wrong-content case being fixed.
      if (detectResumeFailure(tail, handshakePatterns)) return "failed";
      if (detectClaudeHandshake(tail, handshakePatterns)) return "verified";
    }
    if (Date.now() >= deadline) return "timeout";
    await new Promise((r) => setTimeout(r, intervalMs));
  }
}

/**
 * What the pane's process subtree says about `claude` (`terminal_probe_claude`):
 * - `live` / `absent` are readings of the process table; on `live`,
 *   `sessionIds` holds the `--resume` / `--session-id` value of each claude
 *   whose command line carried one.
 * - `remote`: the pane has no local pid, so its subtree cannot be observed.
 * - `unknown`: a local pane whose table could not be read, an IPC failure, or
 *   an unparseable answer — says nothing either way.
 *
 * `root` is the pane's root process from the same table read, present only on
 * `live` / `absent` when the answer carries all three root fields (an older
 * runner sends none): its image, whether the runner counts that image as a
 * shell, and how many processes run under it. `absent` alone is NOT "nothing
 * is running": an npm-installed claude is `node … cli.js`, which the image test
 * reads `absent` — only `root` can say the pane is a bare idle shell.
 */
export interface PaneClaudeProbe {
  state: "live" | "absent" | "remote" | "unknown";
  sessionIds: string[];
  root?: PaneRootProcess;
}

/** The pane's root process as `terminal_probe_claude` read it. */
export interface PaneRootProcess {
  /** Image name (`bash`, `pwsh.exe`, `node`); `null` when the table lacks the root pid. */
  image: string | null;
  /** The runner counts `image` as a shell (never a `claude` of any install). */
  isShell: boolean;
  /** Processes under the root, at any depth. */
  descendants: number;
}

function readRoot(data: {
  rootImage?: unknown;
  rootIsShell?: unknown;
  rootDescendants?: unknown;
}): PaneRootProcess | undefined {
  const { rootImage, rootIsShell, rootDescendants } = data;
  if (rootImage !== null && typeof rootImage !== "string") return undefined;
  if (typeof rootIsShell !== "boolean") return undefined;
  if (typeof rootDescendants !== "number" || !Number.isInteger(rootDescendants)) return undefined;
  if (rootDescendants < 0) return undefined;
  return { image: rootImage, isShell: rootIsShell, descendants: rootDescendants };
}

/**
 * Ask the runner whether a `claude` process is running in the pane's subtree.
 * Never throws — any failure is `unknown`.
 *
 * This is the guard against typing the resume command INTO a live Claude
 * session: the handshake scrape below can false-negative (a TUI redraw the
 * patterns miss, a slow transcript load past the timeout), and then the
 * retype — or the operator's "Retry resume" — lands
 * `--permission-mode bypassPermissions --resume <id>` as a prompt in the
 * running session. The process table does not depend on what the screen shows.
 */
export async function probeClaudeInPane(
  tabId: string,
  invoker: (cmd: string, args: Record<string, unknown>) => Promise<unknown> = invoke,
): Promise<PaneClaudeProbe> {
  try {
    const resp = await invoker("terminal_probe_claude", { terminalId: tabId });
    const data = (
      resp as {
        data?: {
          state?: unknown;
          sessionIds?: unknown;
          rootImage?: unknown;
          rootIsShell?: unknown;
          rootDescendants?: unknown;
        };
      } | null
    )?.data;
    const state = data?.state;
    if (state !== "live" && state !== "absent" && state !== "remote") {
      return { state: "unknown", sessionIds: [] };
    }
    const sessionIds = Array.isArray(data?.sessionIds)
      ? data.sessionIds.filter((v): v is string => typeof v === "string")
      : [];
    const root = state === "remote" ? undefined : readRoot(data ?? {});
    return root ? { state, sessionIds, root } : { state, sessionIds };
  } catch {
    return { state: "unknown", sessionIds: [] };
  }
}

/**
 * Outcome of {@link typeResumeAndVerify}:
 * - `verified` — the requested session is up in the pane (handshake seen, or
 *   a claude launched with that id is running there).
 * - `failed` — the resume is not provably up, INCLUDING when nothing was typed
 *   because the pane could not be checked or already runs a claude that is not
 *   provably this session. `failed` keeps the record's restore-pending guard
 *   and the Retry banner, and a retry re-probes before it types anything.
 */
export type ResumeOutcome = "verified" | "failed";

/**
 * The keystrokes that clear a partially-typed line before a retry retype, so a
 * half-landed first attempt (or terminal-query replies such as a DA1
 * `ESC[?1;2c` that a just-exited CLI left in the shell's input) can't corrupt
 * the second.
 *
 * PSReadLine (Windows) binds a bare ESC to RevertLine. GNU readline and zsh
 * do NOT: there ESC is the META PREFIX, so it combines with the NEXT key
 * typed — the `C` of `CLAUDE_…` became `M-C` (capitalize-word) and the retype
 * ran as `LAUDE_CODE_RESUME_TOKEN_THRESHOLD=…` (reported 2026-10-08 on a Linux
 * runner's restored panes, in the commit message of qontinui-runner#2088). On
 * those shells Ctrl-E (end of line) then Ctrl-U
 * (bash: discard to line start; zsh: kill the whole line) empties the buffer
 * with no prefix state left behind. Pure + exported for unit tests.
 *
 * Keyed on the HOST OS, not the pane's shell: a Git Bash / WSL bash pane on a
 * Windows runner still gets the bare ESC, and a REMOTE (ssh) pane gets the
 * runner host's sequence whatever shell answers at the far end. Those cases
 * are unchanged by this fix (they had the same bug before) and are narrower
 * than the Linux/macOS default.
 */
export function clearLineSequence(isWindows: boolean): string {
  return isWindows ? "\x1b" : "\x05\x15";
}

function platformIsWindows(): boolean {
  // WebView2 (and Node's own navigator) report `Win32`; matched
  // case-insensitively so a differently-cased runtime still counts.
  return typeof navigator !== "undefined" && /^win/i.test(navigator.platform ?? "");
}

export interface TypeAndVerifyOptions extends HandshakeWaitOptions {
  /** Total attempts (initial type + retries). Spec: retry ONCE → 2. */
  attempts?: number;
  /** Delay between typing and the first probe, and before a retry retype. */
  settleMs?: number;
  /**
   * Whether the host is Windows, which picks the retry's line-clear
   * ({@link clearLineSequence}). Defaults to the platform the runner runs on;
   * injectable so tests do not depend on the box they run on.
   */
  isWindows?: boolean;
  /**
   * Injectable writer (tests); defaults to {@link writeWhenReady} declaring
   * the `launch` source: every line this loop types — the resume command, a
   * picker answer, a line clear — is the runner restoring a pane, never a
   * person at the keyboard.
   *
   * Resolving a {@link TerminalWriteResult} is what lets this loop tell a
   * write that reached the PTY from one refused with `TERMINAL_EXITED` /
   * `TERMINAL_WRITE_FAILED`. A doubled writer that resolves `void` (or
   * returns nothing at all) is treated as NO INFORMATION and the loop behaves
   * exactly as it did before — only an explicit failure envelope changes the
   * outcome, so a test double never has to fabricate a success envelope.
   */
  write?: (
    refs: TerminalRefsMap,
    tabId: string,
    text: string,
  ) => Promise<TerminalWriteResult> | TerminalWriteResult | void;
  /**
   * Called with the typed envelope when a resume write is REFUSED. The loop
   * already short-circuits on it; this is the hook that lets the caller log or
   * surface the reason instead of the generic "handshake not observed".
   */
  onWriteFailure?: (failure: Extract<TerminalWriteResult, { success: false }>) => void;
  /**
   * Keystrokes to type (at most ONCE per call) when a probe shows the CLI's
   * "Resume from summary?" picker — see {@link buildPickerAnswer}. This is
   * the FALLBACK answerer: the typed resume command already suppresses the
   * picker via env thresholds under the default full-resume policy (see
   * `buildResumeCmd`), so this only fires on CLI version drift or under the
   * opt-in "summary" policy. Omit to disable.
   */
  pickerAnswer?: string;
  /**
   * Injectable pane probe (tests); defaults to {@link probeClaudeInPane}.
   * Consulted before every write of the resume command — and before the
   * retry's clear-line ESC, which would interrupt a working Claude turn:
   * - `live` → nothing is typed; `verified` when a running claude carries
   *   `sessionId` (case-insensitive), else `failed`. A claude whose command
   *   line could not be read carries no id, so it lands in `failed` too —
   *   never in a state that drops the record's restore-pending guard.
   * - `unknown` → nothing is typed; `failed`. Fail closed: an unreadable table
   *   on a local pane is exactly when the scrape is also likeliest to miss.
   * - `absent` / `remote` → typed as before (a remote pane cannot be probed).
   */
  probeClaude?: (tabId: string) => Promise<PaneClaudeProbe>;
  /** The session being resumed — what a `live` probe is matched against. */
  sessionId?: string;
  /**
   * Skip the probe before attempt 1 because the pane was just created as a
   * plain shell (the boot restore), so no claude can be in it yet — true as
   * long as `createTerminal` runs no startup command. Saves one process-table
   * snapshot per restored tab; attempt 2 is still probed.
   */
  skipFirstProbe?: boolean;
}

/**
 * Type `resumeCmd` into the tab and verify the Claude UI handshake within the
 * timeout; on failure retype the SAME command once and verify again. Resolves
 * `"verified"` on handshake, `"failed"` after all attempts are exhausted.
 *
 * When `pickerAnswer` is set and a probe shows the resume-size picker, the
 * answer is typed once so an unattended resume can't wedge on it. The picker
 * is itself Claude UI, so the same probe also verifies the handshake.
 *
 * REFUSED WRITES short-circuit. The writer now resolves a
 * {@link TerminalWriteResult}; a `TERMINAL_EXITED` envelope fails immediately
 * (no process to hand-shake with, and a retype cannot resurrect the pty) and a
 * `TERMINAL_WRITE_FAILED` one skips straight to the retype. Either way the
 * ~31 s scrollback poll is not spent re-deriving a diagnosis the write already
 * returned — see `writeWhenReady`'s header for the defect this closes.
 */
export async function typeResumeAndVerify(
  terminalRefs: TerminalRefsMap,
  tabId: string,
  resumeCmd: string,
  options: TypeAndVerifyOptions = {},
): Promise<ResumeOutcome> {
  const {
    attempts = 2,
    settleMs = 500,
    isWindows = platformIsWindows(),
    write = (refs: TerminalRefsMap, tab: string, text: string) =>
      writeWhenReady(refs, tab, text, "launch"),
    pickerAnswer,
    onProbe,
    onWriteFailure,
    probeClaude = probeClaudeInPane,
    sessionId,
    skipFirstProbe = false,
    ...waitOpts
  } = options;
  let pickerAnswered = false;
  const probe = (tail: string) => {
    onProbe?.(tail);
    if (pickerAnswer && !pickerAnswered && detectResumePicker(tail)) {
      pickerAnswered = true;
      void write(terminalRefs, tabId, pickerAnswer);
    }
  };
  /**
   * Type `text` and report the REFUSAL envelope, if any. `null` means "no
   * refusal" — either the write landed or the injected writer resolved
   * nothing (no information; treated as landed, the pre-envelope behaviour).
   */
  const typeAndCheck = async (
    text: string,
  ): Promise<Extract<TerminalWriteResult, { success: false }> | null> => {
    const result = await write(terminalRefs, tabId, text);
    if (result && result.success === false) {
      onWriteFailure?.(result);
      console.warn(
        `[resumeVerification] resume write REFUSED for ${tabId}: ${result.error} ${result.hint}`,
      );
      return result;
    }
    return null;
  };
  for (let attempt = 1; attempt <= attempts; attempt++) {
    // Don't type a shell command into a running Claude session. Checked
    // first thing on every attempt: the boot-restore retype and the operator
    // retry can both reach here with claude already up in the pane. This
    // narrows the hazard, it does not close it — keystrokes still buffered
    // behind a slow shell start can reach a claude that starts after the probe,
    // and a claude the image-name match does not recognise reads as absent.
    if (!(attempt === 1 && skipFirstProbe)) {
      const pane = await probeClaude(tabId);
      if (pane.state === "live") {
        const wanted = sessionId?.toLowerCase();
        const same =
          wanted !== undefined && pane.sessionIds.some((id) => id.toLowerCase() === wanted);
        console.warn(
          `[resumeVerification] claude already running in ${tabId} (attempt ${attempt}/${attempts}, ` +
            `${same ? "the requested session" : `not provably ${sessionId ?? "the requested session"}: [${pane.sessionIds.join(", ")}]`}) — not typing the resume command`,
        );
        return same ? "verified" : "failed";
      }
      if (pane.state === "unknown") {
        console.warn(
          `[resumeVerification] could not read ${tabId}'s process tree (attempt ${attempt}/${attempts}) — not typing the resume command`,
        );
        return "failed";
      }
    }
    if (attempt > 1) {
      // Clear any half-typed line from the failed attempt, then retype.
      void write(terminalRefs, tabId, clearLineSequence(isWindows));
      await new Promise((r) => setTimeout(r, settleMs));
    }
    const refusal = await typeAndCheck(resumeCmd);
    if (refusal) {
      // The write never reached a process, so there is nothing to hand-shake
      // WITH: polling the scrollback for up to `timeoutMs` (twice) would spend
      // the whole ~31 s budget confirming what the envelope already said.
      //
      // `TERMINAL_EXITED` is terminal — the pty is gone and a retype cannot
      // change that, so fail immediately. `TERMINAL_WRITE_FAILED` is an IPC
      // failure against a pane that is NOT marked exited, which is exactly the
      // transient the retry exists for: skip this attempt's poll and retype.
      if (refusal.code === TERMINAL_EXITED || attempt === attempts) return "failed";
      continue;
    }
    await new Promise((r) => setTimeout(r, settleMs));
    const outcome = await waitForClaudeHandshake(tabId, { ...waitOpts, onProbe: probe });
    if (outcome === "verified") return "verified";
    if (outcome === "failed") {
      // Definitive negative evidence (unknown session id / session picker):
      // retyping the same command can only reproduce it, and the failure
      // frames persist in the scrollback tail anyway — fail fast. The retry
      // exists for LOST keystrokes (timeout), not for a CLI that answered.
      console.warn(
        `[resumeVerification] resume FAILURE frames observed for ${tabId} (attempt ${attempt}/${attempts})`,
      );
      return "failed";
    }
    console.warn(
      `[resumeVerification] handshake not observed for ${tabId} (attempt ${attempt}/${attempts})`,
    );
  }
  return "failed";
}
