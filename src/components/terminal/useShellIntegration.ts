import { useCallback, useEffect, useRef, useState } from "react";
import type { ShellIntegrationEvent, ShellPromptMark } from "./shellIntegrationEvents";
import type { TerminalInstanceHandle } from "./TerminalInstance";
import type { TranscriptSession } from "./useTranscriptSessions";
import type { SessionState } from "./useZoneLayout";
import { isNeedsInputState } from "./agentTruth";
import {
  fetchLiveClaudeHolders,
  liveSessionIdSet,
  type LiveClaudeSession,
} from "./liveClaudeSessions";
import {
  forkInNewTab,
  resumeFailureNotice,
  resumeInNewTab,
  resumeThrownNotice,
  describeResumeFailure,
  type ResumeAttempt,
  type ResumeInNewTabDeps,
  type ResumeTarget,
} from "./resumeInNewTab";
import {
  forkTabTitle,
  runClaimedResume,
  runClickResume,
  type ClickResumeOptions,
  type ResumeGateChoice,
  type ResumeGatePrompt,
  type ResumeOutcome,
  type StartResumeMode,
} from "./resumeGate";
import { personActsNow, personBehind, type SpawnSource } from "./spawnSource";

/**
 * The prompt-state half of a pane's OSC 633 shell integration
 * ({@link ShellPromptMark}): which of 633;A / 633;C this window last PARSED
 * from the pane's live stream, or derived from a mount's ring replay (which is
 * contiguous with it).
 *
 * Not every prompt promises a 633;C for the next command: PowerShell without
 * PSReadLine, bash < 4.4 and a PowerShell nested prompt draw 633;A but cannot
 * (or must not) vouch for it. A prompt that can sends `633;P;CommandMarks=1`
 * before its 633;A, and the capability is judged PER PROMPT (see
 * {@link UseShellIntegrationResult.announcesCommandStarts}).
 *
 * There is no reading at all for a pane that emitted neither mark (a direct
 * exec such as `bash ./job.sh`, `cmd`) or whose output this window KNOWS it
 * did not parse: dropped while the pane was hidden, overrun out of the ring,
 * spliced out of a resync, painted over by a reconnect, and its unmount each
 * clear both readings (the synthetic `unobserved` event). Those are the loss
 * paths the window can see; the clear is only as complete as that list. A
 * remount's ring replay is parsed in replay mode, its marks summarised once
 * (`replayed_marks`) rather than reported as live — and not at all when output
 * was lost while it was in flight.
 */
export type { ShellPromptMark };

/**
 * The notice for a resume-live dialog cancelled because its page stopped being
 * viewed before the operator answered it. Nothing was typed.
 */
export function resumeCancelledInactiveNotice(
  prompt: Pick<ResumeGatePrompt, "claudeSessionId" | "conversationName">,
): string {
  const who = prompt.conversationName ?? prompt.claudeSessionId.slice(0, 8);
  return `Resume of "${who}" was cancelled because you left its page before answering — nothing was typed; click Resume again to retry`;
}

export interface CommandHistoryEntry {
  command: string;
  exitCode: number;
  timestamp: number;
}

/** The notice an interactive click posts while its liveness read runs. */
export function resumeCheckingNotice(displayName: string): string {
  return `Resuming "${displayName}" — checking whether it is already open…`;
}

/** A page notification, as `useWorkflowGeneration().notification` holds it. */
export type PageNotice = { message: string; type: "success" | "error" } | null;

/**
 * The state update that withdraws `message` if it is still the page's notice,
 * and leaves any newer notice (another click's, a failure's) in place.
 */
export function withdrawNoticeUpdate(message: string): (prev: PageNotice) => PageNotice {
  return (prev) => (prev !== null && prev.message === message ? null : prev);
}

interface UseShellIntegrationParams {
  tabs: Array<{
    id: string;
    title: string;
    workingDir?: string;
    claudeSessionId?: string;
    claudeConfigDir?: string;
  }>;
  updateTab: (
    id: string,
    updates: Partial<{
      title: string;
      workingDir: string;
      claudeSessionId: string;
      claudeConfigDir: string;
      isReconnecting: boolean;
      resumeFailed: boolean;
    }>,
  ) => void;
  renameTab: (id: string, title: string) => void;
  createTerminal: (
    title?: string,
    workingDir?: string,
    tenantId?: string,
    spawnSource?: SpawnSource,
  ) => Promise<string | null>;
  /**
   * Shell-integration marks are an INFERENCE about the session's state, not an
   * event from the agent — so they go through the same door as the screen
   * detector (`useSessionStateTracking`'s `offerInferredState`): ignored for a
   * tab whose verdict is event-sourced, otherwise applied and offered to the
   * runner's reducer.
   */
  offerInferredState: (
    tabId: string,
    compute: (current: SessionState) => SessionState | null,
  ) => void;
  terminalRefs: React.MutableRefObject<Map<string, React.RefObject<TerminalInstanceHandle | null>>>;
  setRightPanelMode: React.Dispatch<
    React.SetStateAction<
      "transcript" | "workflow" | "analysis" | "findings" | "file-ownership" | null
    >
  >;
  setSelectedTranscriptSessionId: React.Dispatch<React.SetStateAction<string | null>>;
  /** Page the resumed tab lands on — recorded in the durable registry. */
  pageId: string;
  /**
   * The operator just resumed a session into this new tab
   * (`useZoneLayout().showSpawnedTab`): in tmux mode it is shown, like any
   * terminal the operator creates; in grid mode its zone comes from the
   * reconcile and this is a no-op.
   */
  onResumedTab?: (tabId: string) => void;
  /**
   * The page's notification: says why a click-resume did not come back
   * (refused, no tab, unverified, or threw), so a click is never silent.
   */
  notify?: (message: string, type: "success" | "error") => void;
  /**
   * Withdraw a notice `notify` posted, if it is still the one showing (see
   * {@link withdrawNoticeUpdate}). The click's "checking…" acknowledgement is
   * withdrawn once its liveness read returns, so it never outlives the check.
   */
  withdrawNotice?: (message: string) => void;
  /**
   * Injectable for tests: the liveness oracle — the gate's read
   * (`fetchLiveClaudeHolders`, rows with their holding panes).
   */
  readLiveSessions?: () => Promise<LiveClaudeSession[] | null>;
  /**
   * Whether this page is the one the operator is viewing. Every page's scope
   * stays mounted, so a click's liveness read can finish after the operator
   * switched away and open its dialog on a page nobody sees. While `false`,
   * any open prompt is answered "cancel" — whichever came first, the switch or
   * the dialog. Defaults to `true`.
   */
  isActive?: boolean;
}

/** Options of an operator resume through the click gate. */
export interface ResumeSessionOptions {
  /**
   * `false` (bulk "resume selected"): never open the resume-live dialog — a
   * live id returns `skipped-live` and an unreadable registry
   * `skipped-unknown`, and failures are left to the caller's summary.
   */
  interactive?: boolean;
  /** From a caller whose click is long past by now (`spawnSource.ts`). */
  startedByPerson?: boolean | null;
}

/** What {@link useShellIntegration}'s `resumeClickInTab` came to. */
export interface ResumeInTabResult {
  outcome: ResumeOutcome;
  /** The tab the attempt opened, `null` when it opened none. */
  tabId: string | null;
  /**
   * The new tab is the conversation's only writer: it verified, and no live
   * process held the id right before it was typed. `false` for a fork and for
   * "Resume anyway", where the original may still be running.
   */
  tookOver: boolean;
  /** Why the attempt failed, when it did. */
  detail?: string;
}

export interface UseShellIntegrationResult {
  commandHistories: Record<string, CommandHistoryEntry[]>;
  handleShellIntegration: (tabId: string, event: ShellIntegrationEvent) => void;
  /**
   * Resume a transcript session (Session Manager, transcript panel, keyboard
   * shortcut) through the click gate — see `resumeGate.runClickResume`.
   */
  handleResumeSession: (
    session: TranscriptSession,
    opts?: ResumeSessionOptions,
  ) => Promise<ResumeOutcome>;
  /** Resume any target through the click gate (Previous Sessions). */
  resumeClick: (target: ResumeTarget, opts?: ClickResumeOptions) => Promise<ResumeOutcome>;
  /**
   * {@link resumeClick}, with what a caller needs to put the resumed tab in
   * another one's place (restart-in-zone); see {@link ResumeInTabResult}.
   */
  resumeClickInTab: (target: ResumeTarget, opts?: ClickResumeOptions) => Promise<ResumeInTabResult>;
  /**
   * The "Since restart" queue's resume — `resumeInNewTab` with its own pre-type
   * liveness refusal (live → `already-running`, unreadable →
   * `liveness-unknown`), and no dialog: the queue reports each item. Held under
   * the same in-flight claim as a click (`runClaimedResume`): an id a click or
   * an earlier item is still resuming is refused as `in-flight`.
   */
  resumeTarget: (target: ResumeTarget, spawnSource?: SpawnSource) => Promise<ResumeAttempt>;
  /** The open resume-live dialog, or `null`. Rendered by `ResumeGateHost`. */
  resumeGatePrompt: ResumeGatePrompt | null;
  /** Open the resume-live dialog and resolve with the operator's choice. */
  askResumeGate: (prompt: ResumeGatePrompt) => Promise<ResumeGateChoice>;
  /** Answer the open dialog (resolves its {@link askResumeGate} promise). */
  answerResumeGate: (choice: ResumeGateChoice) => void;
  handleFirstInput: (tabId: string, input: string) => void;
  /**
   * The last prompt-state mark `tabId`'s shell emitted (see
   * {@link ShellPromptMark}); `undefined` when it has emitted none. Read at
   * call time — it is a ref, not state, so a prompt redraw re-renders nothing.
   */
  lastPromptMark: (tabId: string) => ShellPromptMark | undefined;
  /**
   * Whether `tabId`'s LAST PROMPT carried `633;P;CommandMarks=1` — i.e. that
   * prompt's shell marks the next typed command line with 633;C, so its 633;A
   * can be read as "nothing is running". Judged per prompt: a later prompt
   * without it (a PowerShell nested prompt) withdraws it. Same lifetime as
   * {@link lastPromptMark}.
   */
  announcesCommandStarts: (tabId: string) => boolean;
}

export function useShellIntegration({
  tabs,
  updateTab,
  renameTab,
  createTerminal,
  offerInferredState,
  terminalRefs,
  setRightPanelMode,
  setSelectedTranscriptSessionId,
  pageId,
  onResumedTab,
  notify,
  withdrawNotice,
  readLiveSessions,
  isActive = true,
}: UseShellIntegrationParams): UseShellIntegrationResult {
  // Shell integration: structured command history per tab
  const [commandHistories, setCommandHistories] = useState<Record<string, CommandHistoryEntry[]>>(
    {},
  );
  const pendingCommandRef = useRef<Record<string, string>>({});
  const lastPromptMarkRef = useRef<Record<string, ShellPromptMark>>({});
  /** Tabs whose last prompt carried the capability. */
  const commandMarksRef = useRef<Record<string, true>>({});
  /** Tabs whose capability arrived for a prompt whose 633;A has not yet. */
  const pendingCommandMarksRef = useRef<Record<string, true>>({});
  const lastPromptMark = useCallback(
    (tabId: string): ShellPromptMark | undefined => lastPromptMarkRef.current[tabId],
    [],
  );
  const announcesCommandStarts = useCallback(
    (tabId: string): boolean => commandMarksRef.current[tabId] === true,
    [],
  );

  const handleShellIntegration = useCallback(
    (tabId: string, event: ShellIntegrationEvent) => {
      if (event.type === "prompt_start") {
        lastPromptMarkRef.current[tabId] = "prompt_start";
        // The capability belongs to THIS prompt: carried only if it was sent
        // with it.
        if (pendingCommandMarksRef.current[tabId]) commandMarksRef.current[tabId] = true;
        else delete commandMarksRef.current[tabId];
        delete pendingCommandMarksRef.current[tabId];
      } else if (event.type === "command_execute") {
        lastPromptMarkRef.current[tabId] = "command_execute";
        delete pendingCommandMarksRef.current[tabId];
      } else if (event.type === "command_marks") {
        pendingCommandMarksRef.current[tabId] = true;
      } else if (event.type === "unobserved") {
        // This window lost track of the pane: what its shell reported before
        // is no longer known to be current.
        delete lastPromptMarkRef.current[tabId];
        delete commandMarksRef.current[tabId];
        delete pendingCommandMarksRef.current[tabId];
        return;
      } else if (event.type === "replayed_marks") {
        // A remount's ring replay, summarised: only the marks, never history.
        if (event.mark) lastPromptMarkRef.current[tabId] = event.mark;
        else delete lastPromptMarkRef.current[tabId];
        if (event.announcesCommandStarts) commandMarksRef.current[tabId] = true;
        else delete commandMarksRef.current[tabId];
        if (event.pendingAnnounce) pendingCommandMarksRef.current[tabId] = true;
        else delete pendingCommandMarksRef.current[tabId];
        return;
      }
      if (event.type === "prompt_start") {
        // Shell prompt appeared. A `prompt_start` only means "a shell prompt
        // is being drawn" — NOT that a Claude session is awaiting the user.
        // Claude Code redraws its prompt frequently while idle, so latching
        // every Claude-backed prompt_start to `needs-input` produced the
        // "N need input" phantom (3 sessions, 0 actually waiting). Treat a
        // bare prompt as `idle`; genuine "awaiting input" is detected from
        // the prompt *text* by `sessionStateDetector` (tool-approval / y-n
        // prompts), not from the prompt-start marker. Don't clobber a real
        // `needs-input`/`error` that the detector already set.
        offerInferredState(tabId, (current) =>
          isNeedsInputState(current) || current === "error" ? null : "idle",
        );
      }
      if (event.type === "command_execute") {
        offerInferredState(tabId, () => "working");
      }
      if (event.type === "cwd") {
        updateTab(tabId, { workingDir: event.path });
        // Auto-name tab from project directory if still using default name
        const tab = tabs.find((t) => t.id === tabId);
        if (tab && /^Terminal \d+$/.test(tab.title)) {
          const dirName = event.path.split(/[/\\]/).pop();
          if (dirName) {
            renameTab(tabId, dirName);
          }
        }
      } else if (event.type === "command_line") {
        pendingCommandRef.current[tabId] = event.command;
      } else if (event.type === "command_done") {
        const cmd = pendingCommandRef.current[tabId];
        if (cmd) {
          delete pendingCommandRef.current[tabId];
          setCommandHistories((prev) => ({
            ...prev,
            [tabId]: [
              ...(prev[tabId] ?? []).slice(-99),
              { command: cmd, exitCode: event.exitCode, timestamp: Date.now() },
            ],
          }));
        }
      }
    },
    [updateTab, renameTab, tabs, offerInferredState],
  );

  // ── Resume a session in a new tab ────────────────────────────────────────
  //
  // THE one resume path (`resumeInNewTab`): `createTerminal` + the verified
  // `runVerifiedResume`, the boot restore's own pair. Every one-click Resume
  // (transcript panel, session manager, Previous Sessions) enters through the
  // click gate below (`gatedResume`), which reads liveness first; the "Since
  // restart" bulk resume calls `resumeTarget`, whose pre-type liveness read
  // refuses a live or unreadable id. Single and bulk resume type the same
  // shared command and verify it the same way.
  const newTabDeps = useCallback(
    (): ResumeInNewTabDeps => ({
      createTerminal,
      updateTab,
      terminalRefs: terminalRefs.current,
      pageId,
      onTabCreated: onResumedTab,
      // The pre-type re-read uses the SAME oracle as the gate.
      liveSessionIds: readLiveSessions
        ? async () => {
            const rows = await readLiveSessions();
            return rows === null ? null : liveSessionIdSet(rows);
          }
        : undefined,
    }),
    [createTerminal, updateTab, terminalRefs, pageId, onResumedTab, readLiveSessions],
  );

  const resumeTarget = useCallback(
    (target: ResumeTarget, spawnSource?: SpawnSource): Promise<ResumeAttempt> =>
      runClaimedResume(target, () => resumeInNewTab(newTabDeps(), target, spawnSource)),
    [newTabDeps],
  );

  /**
   * Start a resume the gate cleared or the operator chose: a plain `--resume`
   * (re-checked for liveness right before typing unless the operator chose
   * "Resume anyway"), or a fork into a new conversation.
   */
  const startResume = useCallback(
    (
      target: ResumeTarget,
      mode: StartResumeMode,
      spawnSource: SpawnSource,
    ): Promise<ResumeAttempt> =>
      mode.fork
        ? forkInNewTab(
            newTabDeps(),
            target,
            mode.forkTitle ?? forkTabTitle(null, target.claudeSessionId),
            spawnSource,
          )
        : resumeInNewTab(newTabDeps(), target, spawnSource, { allowLive: mode.allowLive }),
    [newTabDeps],
  );

  // ── The resume-live dialog ───────────────────────────────────────────────
  //
  // One open prompt at a time. A newer prompt cancels the older one rather
  // than leave its caller awaiting forever.
  const [resumeGatePrompt, setResumeGatePrompt] = useState<ResumeGatePrompt | null>(null);
  const gateResolverRef = useRef<((choice: ResumeGateChoice) => void) | null>(null);
  const askResumeGate = useCallback(
    (prompt: ResumeGatePrompt): Promise<ResumeGateChoice> =>
      new Promise<ResumeGateChoice>((resolve) => {
        gateResolverRef.current?.("cancel");
        gateResolverRef.current = resolve;
        setResumeGatePrompt(prompt);
      }),
    [],
  );
  const answerResumeGate = useCallback((choice: ResumeGateChoice) => {
    const resolve = gateResolverRef.current;
    gateResolverRef.current = null;
    setResumeGatePrompt(null);
    resolve?.(choice);
  }, []);
  // A dialog left open when this page's scope unmounts (the page was closed)
  // can never be answered, and its click holds the id's in-flight claim while
  // it waits. Answer it "cancel". `ResumeGateHost` does the same for a dialog
  // it stops showing on a page switch.
  useEffect(() => () => answerResumeGate("cancel"), [answerResumeGate]);
  // A prompt on a page that is not being viewed can never be answered either —
  // and it may open AFTER the switch (the read outlives it), which the host's
  // hide-time cleanup cannot see. Cancel it whenever this page is inactive,
  // and say so: the operator clicked Resume and would otherwise see nothing
  // come of it when they return.
  useEffect(() => {
    if (isActive || !resumeGatePrompt) return;
    notify?.(resumeCancelledInactiveNotice(resumeGatePrompt), "error");
    // eslint-disable-next-line react-hooks/set-state-in-effect -- one-shot cancel of a prompt no one can see; it resolves a waiting click and releases its in-flight claim
    answerResumeGate("cancel");
  }, [isActive, resumeGatePrompt, answerResumeGate, notify]);

  const gatedResume = useCallback(
    (
      target: ResumeTarget,
      opts: ClickResumeOptions = {},
      beforeStart?: () => void,
      onAttempt?: (attempt: ResumeAttempt, mode: StartResumeMode) => void,
    ): Promise<ResumeOutcome> => {
      const asked = personBehind(opts);
      // A non-interactive (bulk) caller reports failures in its own summary.
      const say = opts.interactive === false ? undefined : notify;
      return runClickResume(
        {
          readLive: readLiveSessions ?? fetchLiveClaudeHolders,
          start: async (t, mode) => {
            beforeStart?.();
            // Or somebody has just answered the dialog in between.
            const started = await startResume(t, mode, {
              startedByPerson: asked || personActsNow(),
            });
            onAttempt?.(started, mode);
            return started;
          },
          ask: askResumeGate,
          onFailed: (attempt, t) => {
            const notice = resumeFailureNotice(attempt, t.displayName);
            if (notice) say?.(notice, "error");
          },
          onError: (err, t) => say?.(resumeThrownNotice(err, t.displayName), "error"),
          // The click acknowledges itself at once: the liveness read can take
          // a couple of seconds (a holder census), and a click that shows
          // nothing invites the second click the in-flight claim refuses.
          onChecking: (t) => say?.(resumeCheckingNotice(t.displayName), "success"),
          // ...and withdraws that acknowledgement once the read returns: the
          // dialog, the new tab or a failure notice is the answer from then on.
          onChecked: (t) => withdrawNotice?.(resumeCheckingNotice(t.displayName)),
          onInFlight: (t) =>
            say?.(
              `"${t.displayName}" is already being resumed in this window — wait for it, or finish its dialog`,
              "error",
            ),
        },
        target,
        opts,
      );
    },
    [notify, withdrawNotice, readLiveSessions, startResume, askResumeGate],
  );

  const resumeClick = useCallback(
    (target: ResumeTarget, opts?: ClickResumeOptions): Promise<ResumeOutcome> =>
      gatedResume(target, opts),
    [gatedResume],
  );

  const resumeClickInTab = useCallback(
    async (target: ResumeTarget, opts?: ClickResumeOptions): Promise<ResumeInTabResult> => {
      let made: Omit<ResumeInTabResult, "outcome"> = { tabId: null, tookOver: false };
      const outcome = await gatedResume(target, opts, undefined, (attempt, mode) => {
        made = {
          tabId: attempt.tabId,
          tookOver: attempt.kind === "verified" && !mode.fork && !mode.allowLive,
          ...(attempt.kind === "failed" ? { detail: describeResumeFailure(attempt.failure) } : {}),
        };
      });
      return { outcome, ...made };
    },
    [gatedResume],
  );

  const handleResumeSession = useCallback(
    (session: TranscriptSession, opts: ResumeSessionOptions = {}): Promise<ResumeOutcome> =>
      gatedResume(
        {
          claudeSessionId: session.session_id,
          // The real `--resume` name (`/rename` / ai-title), not the
          // first-message preview in `display_name`.
          displayName: session.resume_name?.trim() || `claude ${session.session_id.slice(0, 8)}`,
          workingDir: session.project_path,
          // The transcript was found under `config_dir`, so that IS the account.
          configDir: session.config_dir || undefined,
        },
        { ...opts, conversationName: session.resume_name },
        () => {
          // Close the transcript panel so the new terminal is visible — only
          // once a tab is actually being opened, so a cancelled dialog leaves
          // the panel the operator was reading.
          setRightPanelMode(null);
          setSelectedTranscriptSessionId(null);
        },
      ),
    [gatedResume, setRightPanelMode, setSelectedTranscriptSessionId],
  );

  // ── Auto-naming from first input ──────────────────────────────────────────

  const handleFirstInput = useCallback(
    (terminalId: string, input: string) => {
      const tab = tabs.find((t) => t.id === terminalId);
      if (!tab) return;
      if (/^Terminal \d+$/.test(tab.title)) {
        renameTab(terminalId, input.slice(0, 30).trim());
      }
    },
    [tabs, renameTab],
  );

  return {
    commandHistories,
    handleShellIntegration,
    handleResumeSession,
    resumeClick,
    resumeClickInTab,
    resumeTarget,
    resumeGatePrompt,
    askResumeGate,
    answerResumeGate,
    handleFirstInput,
    lastPromptMark,
    announcesCommandStarts,
  };
}
