/**
 * THE operator-initiated resume path: open a new tab for a session and type its
 * `--resume`, verified — shared by every one-click Resume (Previous Sessions
 * cards, the transcript panel, the session manager) and by the "Since restart"
 * bulk resume, so single and bulk resume cannot drift apart (plan
 * `2026-10-04-runner-session-roster-restore-picker`, Phase 4).
 *
 * It is the boot restore's own pair — `createTerminal` + `runVerifiedResume`
 * — so the typed command is the shared `buildResumeCmd` (provider-shaped,
 * `CLAUDE_CONFIG_DIR` only for a known non-default account), the handshake is
 * verified with one retry, a failed resume parks the tab in `resumeFailed`
 * (the `SessionFailureBanner` Retry), and the registry OPEN record is written
 * only once the handshake verified. Each call takes its own spawn through the
 * resource guard (`createTerminal`'s `spawnSource`), so a bulk caller has no
 * bypass of it.
 *
 * One-click Resumes reach it through the click gate (`resumeGate.ts`
 * `runClickResume`, plan
 * `2026-10-27-click-resume-forks-a-live-conversation-and-pane-titles-hide-its-identity`
 * Phase 3), which reads liveness first and asks when the conversation is live
 * or liveness is unknown; the gate's "Fork as a new conversation" lands in
 * {@link forkInNewTab}.
 */

import { invoke } from "@tauri-apps/api/core";
import { describeThrown } from "@/lib/utils";
import { loadDefaultConfigHome, resolveAccountDir, typedConfigDir } from "./defaultConfigHome";
import { rememberSessionId } from "./lastKnownSessionIds";
import { fetchLiveClaudeSessionRead } from "./liveClaudeSessions";
import { cliProfilesLoaded, loadCliProfiles, providerDescriptorFor } from "./providerAdapter";
import { runClaimedRestoreResume, withForkSession } from "./resumeGate";
import {
  buildPickerAnswer,
  getResumeSummaryPolicy,
  typeResumeAndVerify,
  type TypeAndVerifyOptions,
} from "./resumeVerification";
import {
  providerRefusal,
  resolveSavedProvider,
  resolveSavedProviders,
  type SavedSessionRow,
} from "./savedSessionProvider";
import {
  buildSessionOpenArgs,
  noteRecordedZone,
  recordedZoneLedgerFor,
  UNZONED_INDEX,
  type OpenRecordTab,
  type SessionOpenArgs,
} from "./sessionRecordArgs";
import type { SpawnSource } from "./spawnSource";
import { buildResumeCmd, decideColdResume, runVerifiedResume } from "./useTerminalInitialization";
import type { PastSession } from "./usePastSessions";
import type { TerminalRefsMap } from "./writeWhenReady";
import type { UnresumedProfileSession } from "./zoneProfileStorage";

/** What to resume. */
export interface ResumeTarget {
  claudeSessionId: string;
  /** The new tab's name — the display-name rule, never the bare `"claude"` label. */
  displayName: string;
  /** The directory the session was launched in (Claude Code scopes sessions by it). */
  workingDir: string;
  /**
   * The account's config dir; `undefined` = the default home. Pass the default
   * home's EXPLICIT path when it is known: the verified resume records it (so
   * the session no longer reads "account unknown"), and the typed command
   * drops it (`runVerifiedResume`). Callers pass an account they KNOW — an
   * unknown account is refused before this point; a dir that cannot be typed
   * safely is refused here (`needs-account`, see `resolveAccountDir`).
   */
  configDir: string | undefined;
  /** Provider owning the session (absent = the row was saved without one: `resolveSavedProvider`). */
  provider?: string;
}

/** Why a resume did not come back. */
export type ResumeFailure =
  | "invalid-session-id"
  | "needs-account"
  | "provider-unknown"
  | "provider-unrecorded"
  | "tab-changed"
  | "terminal-only"
  | "already-running"
  | "liveness-unknown"
  | "in-flight"
  | "not-created"
  | "not-verified"
  | "fork-unavailable"
  | "fork-not-verified";

export type ResumeAttempt =
  | { kind: "verified"; tabId: string }
  | { kind: "failed"; failure: ResumeFailure; tabId: string | null };

/** Operator-facing sentence for a {@link ResumeFailure}. */
export function describeResumeFailure(failure: ResumeFailure): string {
  switch (failure) {
    case "invalid-session-id":
      return "the session id is not shell-safe";
    case "needs-account":
      return "account unknown — its account directory cannot be typed safely (not shell-safe, or possibly the unreadable default account)";
    case "provider-unknown":
      return "the runner's session records could not be read in full, so its CLI is not known and nothing was typed — if the session list shows it, resume it from there";
    case "provider-unrecorded":
      return "the runner has no record of which CLI it belongs to, so nothing was typed — if the session list shows it, resume it from there";
    case "tab-changed":
      return "its tab was closed or now holds another session — nothing was typed";
    case "terminal-only":
      return "the runner does not bring this CLI's conversations back on its own — only its terminal";
    case "already-running":
      return "already running in another window — a second resume would fork it";
    case "liveness-unknown":
      return "could not read which conversations are live — not resumed, it may already be open elsewhere";
    case "in-flight":
      return "a resume of it is already in progress in this window — a second one would fork it";
    case "not-created":
      return "no terminal was created (the resource guard refused or the spawn failed)";
    case "not-verified":
      return "the resume did not verify — see the tab's Retry";
    case "fork-unavailable":
      return "the resume command could not carry --fork-session, so nothing was typed";
    case "fork-not-verified":
      return "the fork did not verify — check its tab";
  }
}

const SESSION_ID_RE = /^[a-zA-Z0-9_-]+$/;

/**
 * The operator-facing notice for a one-click resume that did not come back, or
 * `null` when it did. `not-verified` names the tab's own Retry; every other
 * failure left no tab to look at, so without this it would be silent.
 */
export function resumeFailureNotice(attempt: ResumeAttempt, displayName: string): string | null {
  if (attempt.kind === "verified") return null;
  return `Could not resume "${displayName}": ${describeResumeFailure(attempt.failure)}`;
}

export interface ResumeInNewTabDeps {
  createTerminal: (
    title?: string,
    workingDir?: string,
    tenantId?: string,
    spawnSource?: SpawnSource,
  ) => Promise<string | null>;
  updateTab: (
    id: string,
    updates: Partial<{
      claudeSessionId?: string;
      claudeConfigDir?: string;
      claudeRecordConfigDir?: string;
      sessionProvider?: string;
      isReconnecting?: boolean;
      resumeFailed?: boolean;
      restoreTerminalOnly?: boolean;
      unresumedProfileSession?: UnresumedProfileSession;
    }>,
  ) => void;
  terminalRefs: TerminalRefsMap;
  /** Page the new tab lands on — recorded in the durable registry on verify. */
  pageId: string;
  /**
   * The operator just resumed a session into this new tab
   * (`useZoneLayout().showSpawnedTab`): shown in tmux mode, a no-op in grid
   * mode where the reconcile zones it.
   */
  onTabCreated?: (tabId: string) => void;
  /** Injectable for tests: the live-session ids, or null when unreadable. */
  liveSessionIds?: () => Promise<ReadonlySet<string> | null>;
  /** Injectable for tests: the verified type-and-check. */
  verify?: typeof runVerifiedResume;
  /** Injectable for tests: the verified fork type-and-check. */
  verifyFork?: typeof runVerifiedFork;
  /** Injectable for tests: the default Claude home (see `defaultConfigHome.ts`). */
  defaultConfigHome?: () => Promise<string | null>;
  /** Injectable for tests: the Tauri `invoke`. */
  invokeFn?: (cmd: string, args?: Record<string, unknown>) => Promise<unknown>;
}

/**
 * The pre-type liveness verdict for one id: `already-running` when a live
 * process is visibly hosting it (even on a partial read), `liveness-unknown`
 * when the registry could not be read in full, else `null` (go ahead).
 * `injected` (tests) answers a whole id set, `null` meaning unreadable.
 */
async function preTypeLiveness(
  claudeSessionId: string,
  injected: ResumeInNewTabDeps["liveSessionIds"],
): Promise<"already-running" | "liveness-unknown" | null> {
  if (injected) {
    const live = await injected();
    if (live === null) return "liveness-unknown";
    return live.has(claudeSessionId) ? "already-running" : null;
  }
  const read = await fetchLiveClaudeSessionRead();
  if (read === null) return "liveness-unknown";
  if (read.ids.has(claudeSessionId)) return "already-running";
  return read.partial ? "liveness-unknown" : null;
}

/** How {@link resumeInNewTab} treats a conversation some process may hold. */
export interface ResumeInNewTabOptions {
  /**
   * Skip the pre-type liveness read: the operator chose "Resume anyway" in the
   * resume-live dialog, knowing two processes will write one transcript.
   * Default `false`: a live id is refused (`already-running`) and an
   * unreadable registry is refused too (`liveness-unknown`).
   */
  allowLive?: boolean;
}

/**
 * The account split for a resume: `recordDir` for the registry record only,
 * `typedDir` for the typed command, the tab and the last-known id. `null` when
 * the dir cannot be resumed under (`needs-account`). No dir at all is the
 * default home with no explicit path known.
 */
async function resumeAccountDirs(
  configDir: string | undefined,
  defaultConfigHome: (() => Promise<string | null>) | undefined,
): Promise<{ recordDir: string | undefined; typedDir: string | undefined } | null> {
  if (!configDir?.trim()) return { recordDir: undefined, typedDir: undefined };
  const home = await (defaultConfigHome ?? loadDefaultConfigHome)();
  const dir = resolveAccountDir(configDir, home);
  return dir.kind === "resolved" ? { recordDir: dir.recordDir, typedDir: dir.typedDir } : null;
}

/**
 * Open a tab for `target` and type its verified `--resume`.
 *
 * Liveness is re-read right before the tab is created — the pre-type read the
 * click gate (`resumeGate.runClickResume`) and the bulk queues rely on, since
 * an id can go live between their own read and this one. A session some live
 * process already hosts is refused (`already-running`): typing `--resume`
 * would put a second writer on its transcript. The check reads every session
 * the registry can SEE live, so a session in a readable dir is still refused
 * as `already-running` while another dir cannot be listed. Any other
 * incomplete or UNREADABLE registry is refused as well (`liveness-unknown`, plan
 * `2026-10-27-click-resume-forks-a-live-conversation-and-pane-titles-hide-its-identity`
 * D2): a click must never fall through to a resume that may fork. The only way
 * past either refusal is the dialog's explicit "Resume anyway"
 * (`options.allowLive`).
 *
 * This read cannot see a resume that is still STARTING: two calls for one id
 * can both read it free before either new claude writes its registry file.
 * Every door that types `--resume` therefore holds the id's in-flight claim
 * (`resumeGate.claimResume`) — the click funnel (`runClickResume`), the
 * restore-failed Retry (`runGatedRetry`), the "Since restart" queue
 * (`runClaimedResume`), and the two automatic restores, the boot drain
 * (`drainColdResume`) and the zone-profile restore ({@link resumeProfileBatch}),
 * through `runClaimedRestoreResume`.
 */
export async function resumeInNewTab(
  deps: ResumeInNewTabDeps,
  target: ResumeTarget,
  spawnSource?: SpawnSource,
  options: ResumeInNewTabOptions = {},
): Promise<ResumeAttempt> {
  const { claudeSessionId } = target;
  if (!SESSION_ID_RE.test(claudeSessionId)) {
    return { kind: "failed", failure: "invalid-session-id", tabId: null };
  }
  // Every account passes the same rule the boot restore uses
  // (`resolveAccountDir`). A rejected dir is NOT dropped (that would resume
  // under the default account, failing as "No conversation found") — the
  // resume is refused.
  const dirs = await resumeAccountDirs(target.configDir, deps.defaultConfigHome);
  if (dirs === null) {
    return { kind: "failed", failure: "needs-account", tabId: null };
  }
  const { recordDir, typedDir } = dirs;
  const provider = await resolveSavedProvider(target);
  const refusal = providerRefusal(provider);
  if (provider === null || refusal !== null) {
    return { kind: "failed", failure: refusal ?? "provider-unknown", tabId: null };
  }
  if (!options.allowLive) {
    const verdict = await preTypeLiveness(claudeSessionId, deps.liveSessionIds);
    if (verdict !== null) return { kind: "failed", failure: verdict, tabId: null };
  }

  const tabId = await deps.createTerminal(
    target.displayName,
    target.workingDir,
    undefined,
    spawnSource,
  );
  if (!tabId) return { kind: "failed", failure: "not-created", tabId: null };
  deps.onTabCreated?.(tabId);
  // This tab was CREATED to run the session: note it before the resume is
  // typed, so the session becomes this tab's donor when its open lands here,
  // and no other tab's (review r13 A1). Awaited so the note precedes the
  // typed resume; a failed note costs only the donor mark.
  const call = deps.invokeFn ?? ((cmd, cmdArgs) => invoke(cmd, cmdArgs));
  await call("terminal_session_note_created_pane", { claudeSessionId, terminalId: tabId }).catch(
    (err: unknown) =>
      console.warn(`[TerminalSession] note created pane failed for ${claudeSessionId}:`, err),
  );

  // The tab and the last-known id carry the TYPED form: the default home's
  // explicit path goes to the registry record only (and to the tab's
  // never-typed `claudeRecordConfigDir`, which a Retry records under).
  deps.updateTab(tabId, {
    claudeSessionId,
    claudeConfigDir: typedDir,
    claudeRecordConfigDir: recordDir,
    sessionProvider: provider,
    isReconnecting: true,
  });
  // Durable per-tab id, so a close→reopen of this tab stays resumable.
  rememberSessionId(tabId, claudeSessionId, typedDir, provider);
  // The tab has no zone yet: note the honest UNZONED record so the page's
  // re-resolution backstop corrects it once auto-fill places the tab.
  noteRecordedZone(recordedZoneLedgerFor(deps.pageId), claudeSessionId, UNZONED_INDEX);

  const outcome = await (deps.verify ?? runVerifiedResume)({
    terminalRefs: deps.terminalRefs,
    tabId,
    claudeSessionId,
    configDir: typedDir,
    provider,
    updateTab: deps.updateTab,
    defaultConfigHome: deps.defaultConfigHome,
    // Written only on a VERIFIED handshake. `authoritative`: `--resume` names
    // the exact id, so the binding is known, not inferred.
    recordOpen: {
      claudeSessionId,
      configDir: recordDir,
      workingDir: target.workingDir,
      pageId: deps.pageId,
      zoneIndex: UNZONED_INDEX,
      title: target.displayName,
      terminalId: tabId,
      origin: "authoritative",
      provider,
    },
    // A fresh plain shell: no claude can be in it before the first type.
    verifyOptions: { skipFirstProbe: true },
  });
  return outcome === "verified"
    ? { kind: "verified", tabId }
    : { kind: "failed", failure: "not-verified", tabId };
}

/**
 * Type `claude --resume <id> --fork-session` into a fresh tab and verify the
 * Claude UI handshake — the resume-live dialog's "Fork as a new
 * conversation". The command is the backend-rendered resume
 * (`buildResumeCmd`, the same account and permission rules as every typed
 * resume) with the flag appended by `withForkSession`; a command it cannot
 * append to is not typed (`unavailable`).
 *
 * Unlike `runVerifiedResume` this writes NO registry record and clears NO
 * restore-pending marker: both are keyed by the ORIGINAL id, which another
 * process still holds, while the fork runs under a new id that only the CLI
 * knows at this point. The runner's spawn-time pin and the provider's
 * SessionStart hook bind the new id to the tab, as for any hand-started
 * claude. A failed fork is not parked in `resumeFailed` either — that Retry
 * re-types a plain resume of the tab's bound id, and a fork tab has none.
 */
export async function runVerifiedFork(params: {
  terminalRefs: TerminalRefsMap;
  tabId: string;
  claudeSessionId: string;
  configDir?: string;
  provider: string;
  updateTab: ResumeInNewTabDeps["updateTab"];
  defaultConfigHome?: () => Promise<string | null>;
  /** Injectable for tests: the backend resume render. */
  buildCommand?: typeof buildResumeCmd;
  /** Injectable for tests: the type-and-verify loop. */
  typeAndVerify?: typeof typeResumeAndVerify;
  verifyOptions?: TypeAndVerifyOptions;
}): Promise<"verified" | "failed" | "unavailable"> {
  const { terminalRefs, tabId, claudeSessionId, provider, updateTab } = params;
  const policy = getResumeSummaryPolicy();
  // The fork's resume markers come from the served profile.
  await loadCliProfiles();
  const descriptor = providerDescriptorFor(provider);
  if (descriptor === null) {
    console.warn(
      `[resumeInNewTab] no served CLI profile for ${provider}: ` +
        `fork of ${claudeSessionId} not typed`,
    );
    updateTab(tabId, { isReconnecting: false });
    return "unavailable";
  }
  const home = await (params.defaultConfigHome ?? loadDefaultConfigHome)();
  let cmd: string | null;
  try {
    const resumeCmd = await (params.buildCommand ?? buildResumeCmd)(
      claudeSessionId,
      typedConfigDir(params.configDir, home),
      policy,
      provider,
    );
    cmd = withForkSession(resumeCmd, claudeSessionId);
  } catch (err: unknown) {
    console.warn(`[resumeInNewTab] fork not rendered for ${claudeSessionId}:`, err);
    cmd = null;
  }
  if (cmd === null) {
    updateTab(tabId, { isReconnecting: false });
    return "unavailable";
  }
  const outcome = await (params.typeAndVerify ?? typeResumeAndVerify)(terminalRefs, tabId, cmd, {
    pickerAnswer: buildPickerAnswer(policy),
    handshakePatterns: descriptor.handshakePatterns(),
    sessionId: claudeSessionId,
    // A fresh plain shell: no claude can be in it before the first type.
    skipFirstProbe: true,
    ...params.verifyOptions,
  });
  updateTab(tabId, { isReconnecting: false });
  return outcome;
}

/**
 * Open a tab titled `forkTitle` and fork `target` into it: a NEW conversation
 * whose history is a copy of `target`'s. The live holder is not touched and
 * gains no second writer, so no liveness read gates it. The account rule is
 * the same as {@link resumeInNewTab}'s. The tab is not bound to the original
 * id (that id belongs to the holder); see {@link runVerifiedFork}.
 */
export async function forkInNewTab(
  deps: ResumeInNewTabDeps,
  target: ResumeTarget,
  forkTitle: string,
  spawnSource?: SpawnSource,
): Promise<ResumeAttempt> {
  const { claudeSessionId } = target;
  if (!SESSION_ID_RE.test(claudeSessionId)) {
    return { kind: "failed", failure: "invalid-session-id", tabId: null };
  }
  const dirs = await resumeAccountDirs(target.configDir, deps.defaultConfigHome);
  if (dirs === null) {
    return { kind: "failed", failure: "needs-account", tabId: null };
  }
  const provider = await resolveSavedProvider(target);
  const refusal = providerRefusal(provider);
  if (provider === null || refusal !== null) {
    return { kind: "failed", failure: refusal ?? "provider-unknown", tabId: null };
  }
  const tabId = await deps.createTerminal(forkTitle, target.workingDir, undefined, spawnSource);
  if (!tabId) return { kind: "failed", failure: "not-created", tabId: null };
  deps.onTabCreated?.(tabId);
  deps.updateTab(tabId, { isReconnecting: true });
  const outcome = await (deps.verifyFork ?? runVerifiedFork)({
    terminalRefs: deps.terminalRefs,
    tabId,
    claudeSessionId,
    configDir: dirs.typedDir,
    provider,
    updateTab: deps.updateTab,
    defaultConfigHome: deps.defaultConfigHome,
  });
  if (outcome === "verified") return { kind: "verified", tabId };
  return {
    kind: "failed",
    failure: outcome === "unavailable" ? "fork-unavailable" : "fork-not-verified",
    tabId,
  };
}

/** Why the zone-profile restore typed no resume for one session. */
export type ProfileResumeSkip = "in-flight" | "skip-alive" | "skip-unknown";

/**
 * The zone-profile restore's typed resumes: one per item, each under the id's
 * in-flight claim (`resumeGate.runClaimedRestoreResume`), so a click in the
 * seconds before the restored claude registers cannot start a second writer.
 *
 * ONE registry read covers the batch (`decideColdResume` over it, read lazily
 * by the first item that holds its claim): the loop types back to back within
 * milliseconds, so that read IS "immediately before typing" for all of them.
 * An id whose claim is already held is skipped as alive (`in-flight`), like a
 * live one; an unreadable registry skips every item (`skip-unknown`).
 * `resumeOne` is started, not awaited, and the claim stays held until it
 * settles plus the grace.
 *
 * Each item's provider is settled FIRST (`resolveSavedProviders`, one records
 * read for the batch, none when every item names its own), so it never sits
 * between the liveness read and the typing. `resumeOne` is handed the answer;
 * `null` means it could not be read.
 */
export async function resumeProfileBatch<T extends SavedSessionRow>(
  items: readonly T[],
  deps: {
    readLiveIds: () => Promise<ReadonlySet<string> | null>;
    resumeOne: (item: T, provider: string | null) => Promise<unknown>;
    onSkip?: (item: T, why: ProfileResumeSkip) => void;
  },
): Promise<void> {
  let liveIds: Promise<ReadonlySet<string> | null> | undefined;
  const readOnce = () => (liveIds ??= deps.readLiveIds());
  const providers = await resolveSavedProviders(items);
  for (const [i, item] of items.entries()) {
    const result = await runClaimedRestoreResume(
      item.claudeSessionId,
      async () => decideColdResume(await readOnce(), item.claudeSessionId),
      () => deps.resumeOne(item, providers[i]),
    );
    if (result.kind === "typing") continue;
    deps.onSkip?.(
      item,
      result.kind === "skip-alive" && result.inFlight ? "in-flight" : result.kind,
    );
  }
}

export interface ResumeProfileSessionDeps {
  terminalRefs: TerminalRefsMap;
  updateTab: ResumeInNewTabDeps["updateTab"];
  /** The tab as it is NOW, not as the caller captured it; `undefined` once it is closed. */
  currentTab: (tabId: string) => { claudeSessionId?: string } | undefined;
  /**
   * Surfaces an operator-facing notice — the page's notification, the same
   * one a Previous Sessions resume reports through (`pastSessionResumeTarget` / `resumeClick`).
   */
  notify: (message: string) => void;
  /** Injectable for tests: the verified type-and-check. */
  verify?: typeof runVerifiedResume;
  /** Injectable for tests: the default Claude home. */
  defaultConfigHome?: () => Promise<string | null>;
  /** Injectable for tests: the Tauri `invoke`. */
  invokeFn?: (cmd: string, args?: Record<string, unknown>) => Promise<unknown>;
}

/**
 * Resume a zone-profile session into the tab its zone already holds — the
 * same account rule and the same verified, typed choke point
 * (`runVerifiedResume`) as every other resume. `recordOpen` is the open
 * record for the verified branch; its `configDir` is replaced by the explicit
 * path, while the tab carries the typed form, so a profile saved from it never
 * stores the default home as a dir to type. The caller has already gated the
 * id (shell-safe, not live elsewhere).
 *
 * Like the boot drain, the session is marked restore-pending before the
 * resume is typed, so a failed verification parks the tab in its Retry with
 * the open record protected from the liveness poll's close; the verified
 * branch of `runVerifiedResume` clears the marker. An account that cannot be
 * resumed under is not typed: the session is held as awaiting an account (so
 * the poll keeps it open on the roster) and the refusal is surfaced.
 *
 * The provider is held to the boot restore's rule (`classifyRestoreAction`),
 * because a page's active profile is applied at boot with nobody asking for the
 * resume: only a provider whose profile claims a full restore is typed. Any
 * other — a terminal-only CLI, or one the runner serves no profile for — leaves
 * the zone its terminal and says so through the same note a boot restore shows.
 * A provider that is not known — unreadable (`null`), or `unknown` with no
 * record of the session — types nothing either: the reason is surfaced and the
 * tab is parked in its Retry, which asks again. The tab then carries exactly
 * what the profile saved, so a saved `unknown` is never mistaken for a row
 * saved without a provider, which with no record reads as the legacy CLI.
 *
 * The caller chose the tab before several reads, so it is looked up again once
 * they are done (`tab-changed`): a tab closed or bound to another session in
 * the meantime is not stamped, and its session is neither marked nor typed. The
 * operator is told, unless the tab was closed: closing it was their answer.
 */
export async function resumeProfileSession(
  deps: ResumeProfileSessionDeps,
  args: {
    tabId: string;
    claudeSessionId: string;
    configDir: string | undefined;
    /** Provider owning the session, as `resumeProfileBatch` settled it; `null` = unreadable. */
    provider: string | null;
    /** The provider as the profile saved it, before it was settled. */
    savedProvider: string | undefined;
    recordOpen: SessionOpenArgs;
  },
): Promise<ResumeAttempt> {
  const { tabId, claudeSessionId } = args;
  const refusal = providerRefusal(args.provider);
  const provider = refusal === null ? args.provider : null;
  const label = args.recordOpen.title || `claude ${claudeSessionId.slice(0, 8)}`;
  const call = deps.invokeFn ?? ((cmd, cmdArgs) => invoke(cmd, cmdArgs));
  // Profiles that did not load say nothing about the provider: that case falls
  // through to `runVerifiedResume`, which types nothing and leaves a Retry.
  await loadCliProfiles();
  const dirs = await resumeAccountDirs(args.configDir, deps.defaultConfigHome);
  // Nothing is awaited between this check and the stamp below.
  const tab = deps.currentTab(tabId);
  if (!tab || (tab.claudeSessionId && tab.claudeSessionId !== claudeSessionId)) {
    const changed: ResumeAttempt = { kind: "failed", failure: "tab-changed", tabId: null };
    // Named by id: `label` is the title of the tab, now the OTHER session's.
    const notice = tab && resumeFailureNotice(changed, `session ${claudeSessionId.slice(0, 8)}`);
    if (notice) deps.notify(notice);
    return changed;
  }
  if (
    provider !== null &&
    cliProfilesLoaded() &&
    providerDescriptorFor(provider)?.restoreTier() !== "full"
  ) {
    // The tab stays a shell: the session may be running in another one, and its
    // record must not move here. Only the next save of the profile reads this.
    deps.updateTab(tabId, {
      restoreTerminalOnly: true,
      unresumedProfileSession: {
        claudeSessionId,
        claudeConfigDir: dirs === null ? args.configDir : dirs.typedDir,
        provider,
      },
    });
    return { kind: "failed", failure: "terminal-only", tabId };
  }
  if (dirs === null) {
    const refused: ResumeAttempt = { kind: "failed", failure: "needs-account", tabId: null };
    await call("terminal_session_mark_awaiting_account", { claudeSessionId }).catch(
      (err: unknown) =>
        console.warn(
          `[TerminalSession] could not hold needs-account session ${claudeSessionId}:`,
          err,
        ),
    );
    const notice = resumeFailureNotice(refused, label);
    if (notice) deps.notify(notice);
    return refused;
  }
  deps.updateTab(tabId, {
    claudeSessionId,
    claudeConfigDir: dirs.typedDir,
    claudeRecordConfigDir: dirs.recordDir,
    sessionProvider: provider ?? args.savedProvider,
    ...(provider === null && { isReconnecting: false, resumeFailed: true }),
  });
  // `boot: false`: an operator-initiated resume, not a boot restore — the
  // backend sets only the pending marker (never the boot-restore census
  // stamps) and only on an open row.
  await call("terminal_session_mark_restore_pending", { claudeSessionId, boot: false }).catch(
    (err: unknown) =>
      console.warn(`[TerminalSession] mark restore-pending failed for ${claudeSessionId}:`, err),
  );
  if (provider === null) {
    const parked: ResumeAttempt = {
      kind: "failed",
      failure: refusal ?? "provider-unknown",
      tabId,
    };
    const notice = resumeFailureNotice(parked, label);
    if (notice) deps.notify(notice);
    return parked;
  }
  const outcome = await (deps.verify ?? runVerifiedResume)({
    terminalRefs: deps.terminalRefs,
    tabId,
    claudeSessionId,
    configDir: dirs.typedDir,
    provider,
    updateTab: deps.updateTab,
    defaultConfigHome: deps.defaultConfigHome,
    recordOpen: { ...args.recordOpen, configDir: dirs.recordDir },
  });
  return outcome === "verified"
    ? { kind: "verified", tabId }
    : { kind: "failed", failure: "not-verified", tabId };
}

/**
 * The `SessionFailureBanner` Retry's resume arguments for `tab`: the TYPED dir
 * for the command, and the tab's never-typed `claudeRecordConfigDir` for the
 * open record re-asserted on a verified handshake — so a Retry of a
 * default-home session (typed form `undefined`) still records its account.
 * `null` when the tab carries no session. No `origin` in the record, so the
 * backend preserves the row's existing origin.
 */
export function retryResumeArgs(params: {
  tab: Pick<OpenRecordTab, "id"> & {
    claudeSessionId?: string;
    claudeConfigDir?: string;
    claudeRecordConfigDir?: string;
  };
  assignments: Record<number, string>;
  tabs: OpenRecordTab[];
  pageId: string;
  /** The session's provider, as `resolveSavedProvider` settled it for the tab. */
  provider?: string;
}): { claudeSessionId: string; configDir: string | undefined; recordOpen: SessionOpenArgs } | null {
  const { tab, assignments, tabs, pageId, provider } = params;
  if (!tab.claudeSessionId) return null;
  return {
    claudeSessionId: tab.claudeSessionId,
    configDir: tab.claudeConfigDir,
    recordOpen: buildSessionOpenArgs({
      assignments,
      tabs,
      tabId: tab.id,
      claudeSessionId: tab.claudeSessionId,
      configDir: tab.claudeRecordConfigDir ?? tab.claudeConfigDir,
      pageId,
      provider,
    }),
  };
}

/** The operator-facing notice for a resume that THREW (an IPC that rejected). */
export function resumeThrownNotice(err: unknown, displayName: string): string {
  return `Could not resume "${displayName}": ${describeThrown(err, "resume failed")}`;
}

/**
 * A Previous Sessions card's one-click Resume, before it enters THE resume
 * funnel (`useShellIntegration().resumeClick`, which gates it on liveness and
 * says when it did not come back): the target to resume, or the notice for a
 * card that cannot be resumed at all — an unknown account or no directory,
 * refused before any tab. The directory is THE resume-dir rule's
 * (`resumeDir`: the launch dir, else its worktree root), the same one the copy
 * line uses.
 */
export function pastSessionResumeTarget(
  ps: Pick<
    PastSession,
    "claudeSessionId" | "resumeName" | "resumeAccount" | "resumeDir" | "provider"
  >,
):
  | { kind: "target"; target: ResumeTarget; conversationName: string | null }
  | { kind: "refused"; notice: string } {
  const displayName = ps.resumeName || `claude ${ps.claudeSessionId.slice(0, 8)}`;
  if (!ps.resumeAccount.known || !ps.resumeDir) {
    return {
      kind: "refused",
      notice: `Could not resume "${displayName}": ${
        ps.resumeAccount.known
          ? "no working directory was recorded"
          : "the account it ran under is unknown"
      }`,
    };
  }
  return {
    kind: "target",
    target: {
      claudeSessionId: ps.claudeSessionId,
      displayName,
      workingDir: ps.resumeDir,
      configDir: ps.resumeAccount.configDir ?? undefined,
      provider: ps.provider,
    },
    conversationName: ps.resumeName?.trim() || null,
  };
}
