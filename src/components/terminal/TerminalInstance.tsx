import {
  useEffect,
  useRef,
  useState,
  useCallback,
  forwardRef,
  memo,
  useImperativeHandle,
} from "react";
import { FilePathLinkProvider } from "./FilePathLinkProvider";
import { invoke } from "@tauri-apps/api/core";
import { useUIBridgeOptional } from "@qontinui/ui-bridge";
import { createTerminalBackend } from "./backends";
import type {
  BackendType,
  ITerminalBackend,
  ScrollbackRingWindow,
  TerminalSearchResults,
} from "./backends";
import { NOTHING_KNOWN, PaneNotice, type PaneFacts } from "./PaneNotice";
import { TerminalFindBar } from "./TerminalFindBar";
import { paintGrid, type GridSnapshot } from "./paintGrid";
import { getTerminalDebug, recordPaintGrid, type PaintGridLogEntry } from "./terminalDebug";
import { instanceStorage } from "@/lib/instance-storage";
import { readClipboard, writeClipboard } from "@/lib/clipboard";
import { consumeInputChunk } from "./consumeInputChunk";
import { preparePasteData } from "./preparePaste";
import { claimPasteChord } from "./pasteChord";
import { attachBridgeInputRegistration } from "./bridgeInputRegistration";
import { registerMountedTerminalView } from "./mountedTerminalViews";
import { toPtySequence } from "./terminalKeySequence";
import { guardedHandler } from "@/lib/ui-bridge/guardedHandler";
import {
  GET_SCROLLBACK_SCHEMA,
  SEND_KEYS_SCHEMA,
  TEXT_PAYLOAD_SCHEMA,
} from "./terminalPaneActionSchemas";
import {
  DEFAULT_SCROLLBACK_MAX_LINES,
  requireMaxLines,
  scrollbackTail,
} from "./terminalScrollbackParams";
import { PASTE_TEXT_INVALID, WRITE_TEXT_INVALID, requireTextPayload } from "./terminalTextPayload";
import { terminalViewAttrs } from "./terminalInFront";
import { takeSourceVerdict, terminalWriteArgs, type WriteSource } from "./terminalWrite";
import {
  buildWriteFailure,
  readClipboardForPaste,
  throwIfWriteFailed,
  type TerminalWriteResult,
} from "./terminalWriteResult";
import { wheelToLineDelta, DEFAULT_CELL_HEIGHT_PX } from "./wheelScroll";
import { matchScrollShortcut } from "./scrollKeys";
import {
  noteDecode,
  noteRingReplay,
  noteWriteRendered,
  transportClockStart,
} from "./transportStats";
import { REMOTE_HISTORY_EVENT, type RemoteHistoryDetail } from "./remoteTabs";
import { RenderAckAccumulator, ACK_FLOOR_INTERVAL_MS } from "./flowControl";
import { AckedWriteQueue } from "./ackedWriteQueue";
import { PaneOutputStream, decodeOutputPayload } from "./paneOutputStream";
import { RingResync } from "./ringResync";
import { allParsed, replayRing } from "./ringReplay";
import { TerminalAnswers } from "./terminalAnswers";
import { useWindowAssignments } from "./contexts/WindowAssignmentsContext";
import {
  registerTerminalOutputHandler,
  terminalOutputListening,
  whenTerminalOutputListening,
  registerTerminalExitHandler,
  type TerminalOutputPayload,
} from "./terminalEventDemux";
import { declarePaneTier } from "./terminalVisibilityTiers";
import {
  PaneVisibilityService,
  mountBootstrapPlan,
  type MountBootstrapPlan,
} from "./paneVisibilityService";
import { setWebglSlotVisible } from "./backends/webglContextLru";
import {
  LIVE_TERMINAL_SCROLLBACK,
  paneScrollbackCap,
  terminalFinished,
  watchTerminalFinished,
} from "./finishedPaneScrollback";
import {
  shellMarksSink,
  type ShellIntegrationEvent,
  type ShellMarksSink,
} from "./shellIntegrationEvents";
import { describeThrown } from "@/lib/utils";
import { withTimeout } from "@/lib/withTimeout";

export type { TerminalWriteResult } from "./terminalWriteResult";

export interface TerminalInstanceHandle {
  getSelection: () => string;
  hasSelection: () => boolean;
  /**
   * Write to the PTY. Resolves with a {@link TerminalWriteResult} — it does
   * NOT throw, and it does NOT silently succeed on a dead terminal. Callers
   * that don't care may ignore the promise; the ones that report to an
   * operator or an automation client must not.
   *
   * `source` declares who is writing (see `terminalWrite.ts`): the runner
   * counts only `keyboard` and `operator_action` as a person at the keyboard.
   */
  writeToTerminal: (text: string, source: WriteSource) => Promise<TerminalWriteResult>;
  /**
   * Write raw output data directly to the terminal display without sending to the PTY.
   * Used for replaying saved scrollback buffers on session restore.
   */
  writeToDisplay: (data: string) => void;
  /** Read up to `maxLines` lines from the terminal scrollback buffer. */
  getScrollback: (maxLines?: number) => string;
  /** Scroll the terminal viewport to the very bottom. */
  scrollToBottom: () => void;
  /** Give the terminal keyboard focus, so typing goes to this session. */
  focus: () => void;
}

export type { ShellIntegrationEvent } from "./shellIntegrationEvents";

interface TerminalInstanceProps {
  terminalId: string;
  visible: boolean;
  /**
   * The terminal page this instance belongs to. Feeds the stdin ownership
   * gate: a page-bound pop-out window claims stdin for ALL of its page's tabs,
   * including the ones that carry no `session_owner` entry (e.g. every tab
   * after a restart, where the owner map is deliberately cleared).
   *
   * REQUIRED on purpose. A mount site that forgets it renders a terminal that
   * is permanently stdin-dead in a page-bound pop-out — and nothing goes red,
   * which is exactly the bug this prop exists to fix. Keeping it required puts
   * that guarantee in `tsc` instead of in a test that scans source text.
   */
  pageId: string;
  /** Which terminal backend to use. Defaults to "xterm". */
  backendType?: BackendType;
  /** True when this instance is reconnecting to an existing Rust PTY session. */
  isReconnecting?: boolean;
  /** Called after scrollback buffer has been replayed and live events are flowing. */
  onReconnected?: () => void;
  onExit?: (exitCode: number | null) => void;
  onSelectionChange?: (hasSelection: boolean) => void;
  onFirstInput?: (input: string) => void;
  /**
   * Called for EVERY non-empty newline-terminated input line typed into
   * the terminal. Unlike `onFirstInput`, this is ungated and fires on
   * every subsequent line — the consumer (e.g. `useMidSessionProbe`)
   * applies its own debouncing / rate-limiting / gating.
   */
  onUserInputLine?: (input: string) => void;
  /** Called when the shell emits an OSC 633 shell integration event. */
  onShellIntegration?: (event: ShellIntegrationEvent) => void;
  /**
   * Called with the latest OSC 0 / OSC 2 title observed by the Rust grid.
   * Fires from the bootstrap paint and from the ~1s ack-timer title poll
   * whenever the grid's `title` differs from the previous value. (The poll
   * replaced the retired periodic idle paint as the title source — Phase 2 of
   * `plans/2026-06-13-terminal-rendering-robustness.md`.)
   */
  onTitleChange?: (title: string) => void;
}

// `TerminalOutputEvent` and `TerminalExitEvent` are imported from
// `@qontinui/shared-types/tauri-events` — generated from the canonical Rust
// structs in `qontinui-schemas/rust/src/terminal.rs`. Future serde renames
// will break this file at compile time instead of silently dropping events.

const encoder = new TextEncoder();

/** A pane whose history takes longer goes on without it, and gets it when it comes. */
const HISTORY_PATIENCE_MS = 5_000;

/** The control character that ends an open escape sequence. */
const CANCEL = new Uint8Array([0x18]);

/** The answer of `terminal_get_grid`. */
interface GridAnswer {
  success: boolean;
  data: GridSnapshot | null;
}

/** The grid paint: whether it ran, and the snapshot's stream offset. */
interface GridPaint {
  painted: boolean;
  offset: number | undefined;
}
const NOT_PAINTED: GridPaint = { painted: false, offset: undefined };

/** Default terminal options shared by all backends. */
const TERMINAL_OPTIONS = {
  cursorBlink: true,
  cursorStyle: "block" as const,
  fontSize: 14,
  fontFamily:
    "'Cascadia Code', 'Fira Code', 'JetBrains Mono', Menlo, Monaco, 'Courier New', monospace",
  lineHeight: 1.2,
  scrollback: LIVE_TERMINAL_SCROLLBACK,
  // VS Code parity: Alt+click moves the shell cursor to the clicked column
  // (synthesized arrow keys; `terminal.integrated.altClickMovesCursor` is ON
  // by default in VS Code), and double-click word selection uses VS Code's
  // separator set (adds backtick, box-drawing dash, smart quotes, pipe to
  // xterm's default).
  altClickMovesCursor: true,
  wordSeparator: " ()[]{}',\"`─‘’“”|",
  theme: {
    background: "#1a1b26",
    foreground: "#c0caf5",
    cursor: "#c0caf5",
    selectionBackground: "#33467c",
    selectionForeground: "#c0caf5",
    black: "#15161e",
    red: "#f7768e",
    green: "#9ece6a",
    yellow: "#e0af68",
    blue: "#7aa2f7",
    magenta: "#bb9af7",
    cyan: "#7dcfff",
    white: "#a9b1d6",
    brightBlack: "#414868",
    brightRed: "#f7768e",
    brightGreen: "#9ece6a",
    brightYellow: "#e0af68",
    brightBlue: "#7aa2f7",
    brightMagenta: "#bb9af7",
    brightCyan: "#7dcfff",
    brightWhite: "#c0caf5",
  },
};

/**
 * Scrollback cap applied once a terminal's process has exited.
 *
 * A dead pane never produces more output, but it stays mounted (often
 * indefinitely — see `useTerminalManager.closeTerminal`, the only path that
 * disposes the backend) so the operator can still read its result. At the live
 * `LIVE_TERMINAL_SCROLLBACK` cap each xterm buffer retains ~20MB of cell storage, and
 * under a heavy multi-session workload these finished panes accumulate until
 * the WebView2 renderer hits its memory ceiling and crashes with
 * "Error code: out of memory". Trimming the buffer to its tail on exit releases
 * the bulk of that storage while keeping the recent output readable (the full
 * scrollback is persisted Rust-side for session restore regardless).
 *
 * A hidden pane whose session is finished but still running is trimmed to the
 * same cap, reversibly: see `finishedPaneScrollback.ts`.
 */
const DEAD_TERMINAL_SCROLLBACK = 2000;

/** How often, and how many times, an exit looks whether the pane is at rest: 10 s. */
const EXIT_LOOK_MS = 20;
const EXIT_LOOKS = 500;

/**
 * How long a filled pane holds its output or its size back for what it asked the
 * runner for.
 */
const PICTURE_WAIT_MS = 5_000;

/**
 * Title-poll cadence for a pane in the hidden ("quiet") visibility tier.
 *
 * Half the rate of the ~1 Hz poll a visible pane rides on its ack timer: the
 * operator cannot read a hidden pane's output, but its tab title still labels
 * it in the tab strip / unzoned chips / compact zone cards, so the title must
 * stay fresh. Two seconds matches the freshness bar the plan sets for the
 * other mount-independent signals (state chips, sparklines).
 */
const QUIET_TITLE_POLL_INTERVAL_MS = 2000;

/**
 * `memo(forwardRef(...))` (plan `2026-07-28-runner-many-sessions-performance`
 * Phase 1). The xterm host is the single most expensive node in the zone tree
 * and it re-rendered on every parent render — a state-duration tick, a
 * sparkline update, any context churn. Its props are stabilized at the ZoneGrid
 * call site (`instanceHandlers`), so the memo genuinely holds and the only
 * re-renders left are real prop changes (visibility, reconnect state).
 */
const TerminalInstanceInner = forwardRef<TerminalInstanceHandle, TerminalInstanceProps>(
  function TerminalInstanceRender(
    {
      terminalId,
      visible,
      pageId,
      backendType: backendTypeProp,
      isReconnecting,
      onReconnected,
      onExit,
      onSelectionChange,
      onFirstInput,
      onUserInputLine,
      onShellIntegration,
      onTitleChange,
    },
    ref,
  ) {
    const uiBridge = useUIBridgeOptional();
    /**
     * Live mirror of the bridge context for the mount effect.
     *
     * That effect deliberately does not list `uiBridge` in its deps (it is
     * stable context), so anything it captures is frozen at mount — including
     * a `registry` that was still `null` at that instant. The bridge-element
     * retry loop must read the CURRENT value on every attempt, or it would
     * poll a stale null forever and defeat its own purpose. Updated in an
     * effect declared ABOVE the mount effect, so it is already current the
     * first time the loop runs.
     */
    const uiBridgeRef = useRef(uiBridge);
    useEffect(() => {
      uiBridgeRef.current = uiBridge;
    }, [uiBridge]);
    // Resolve backend type: explicit prop > instanceStorage > "xterm"
    const backendType: BackendType =
      backendTypeProp ??
      ((instanceStorage.getItem("terminal-backend") as BackendType | null) || "xterm");
    // Resolve GPU acceleration policy (xterm only): instanceStorage > "auto".
    // "dom" forces the pure-DOM renderer (never ghosts) — user escape hatch
    // and the force-DOM diagnostic lever for the ghosting investigation.
    const gpuAcceleration: "auto" | "dom" =
      instanceStorage.getItem("terminal-gpu-acceleration") === "dom" ? "dom" : "auto";
    const containerRef = useRef<HTMLDivElement>(null);
    const backendRef = useRef<ITerminalBackend | null>(null);
    const bytesReceivedRef = useRef(0);
    // Stable refs for callbacks to avoid effect re-runs
    const onExitRef = useRef(onExit);
    onExitRef.current = onExit;
    const onSelectionChangeRef = useRef(onSelectionChange);
    onSelectionChangeRef.current = onSelectionChange;
    const onFirstInputRef = useRef(onFirstInput);
    onFirstInputRef.current = onFirstInput;
    const onUserInputLineRef = useRef(onUserInputLine);
    onUserInputLineRef.current = onUserInputLine;
    const onReconnectedRef = useRef(onReconnected);
    onReconnectedRef.current = onReconnected;
    const onShellIntegrationRef = useRef(onShellIntegration);
    onShellIntegrationRef.current = onShellIntegration;
    const onTitleChangeRef = useRef(onTitleChange);
    onTitleChangeRef.current = onTitleChange;
    // Phase 1 (pop-out windows): owner-gated stdin. Only the window that owns
    // this session forwards user input to the PTY; during a transient
    // double-mount (a tab moving between windows) this prevents double-SEND
    // (output still double-renders identically — benign). Kept in a ref so the
    // long-lived onData/onBinary closures read the freshest value. Defaults to
    // owned (true) in the single-window / no-provider case.
    //
    // `pageId` is passed so the gate asks the SAME question the renderer asks:
    // a page-bound pop-out owns every tab of its page, including tabs with no
    // `session_owner` entry. Without it those tabs render but never type.
    const { isOwned } = useWindowAssignments();
    const isOwnedRef = useRef(true);
    isOwnedRef.current = isOwned(terminalId, pageId);
    /**
     * Most-recently reported title — guards `onTitleChange` against firing on
     * every title poll (~1s ack-timer cadence) when the title is unchanged.
     */
    const lastTitleRef = useRef<string | null>(null);
    const firstInputReportedRef = useRef(false);
    const inputAccumulatorRef = useRef("");
    // Fractional carry for the Shift+wheel local-scroll override — sub-line
    // pixel deltas (trackpads) accumulate here so slow scrolling advances
    // smoothly instead of snapping a whole line per tick. See `wheelScroll.ts`.
    const wheelScrollAccumRef = useRef(0);
    /**
     * Visibility tier for this pane (Phase 2 / A4). Owned by the init effect
     * (it drives that effect's timers, observer and output routing) and read
     * by the `visible`-prop effect below, which must NOT re-run the init
     * effect — remounting a terminal on every maximize/compact toggle would
     * cost far more than the throttling saves.
     */
    const paneServiceRef = useRef<PaneVisibilityService | null>(null);
    /** This mount's shell-marks sink, for the `visible`-prop effect (see `resumed`). */
    const shellMarksRef = useRef<ShellMarksSink | null>(null);
    const visibleRef = useRef(visible);
    visibleRef.current = visible;

    // ── Find-in-terminal (VS Code Ctrl+F parity) ─────────────────────────
    // State drives the TerminalFindBar overlay; the refs mirror it so the
    // backend key handler (created once in the init effect) and runFind can
    // read fresh values without re-running the effect.
    const [findOpen, setFindOpen] = useState(false);
    // Bumped on every Ctrl+F so a re-press while already open remounts the
    // bar (key prop), refocusing + selecting the query like VS Code.
    const [findFocusSeq, setFindFocusSeq] = useState(0);
    const [findQuery, setFindQuery] = useState("");
    const [findOpts, setFindOpts] = useState({
      caseSensitive: false,
      wholeWord: false,
      regex: false,
    });
    const [findResults, setFindResults] = useState<TerminalSearchResults>({
      resultIndex: -1,
      resultCount: 0,
    });
    const findQueryRef = useRef(findQuery);
    findQueryRef.current = findQuery;
    const findOptsRef = useRef(findOpts);
    findOptsRef.current = findOpts;

    /**
     * Run a search pass against the backend. `incremental` keeps the active
     * match anchored while the operator types (VS Code behavior); plain
     * next/prev navigation passes false to advance. Invalid regexes are
     * swallowed — the addon throws on bad patterns mid-typing (e.g. "[").
     */
    const runFind = useCallback((direction: "next" | "prev", incremental = false) => {
      const b = backendRef.current;
      if (!b) return;
      const q = findQueryRef.current;
      if (!q) {
        b.clearSearch();
        setFindResults({ resultIndex: -1, resultCount: 0 });
        return;
      }
      const opts = { ...findOptsRef.current, incremental };
      try {
        if (direction === "next") b.findNext(q, opts);
        else b.findPrevious(q, opts);
      } catch {
        // Invalid regex while typing — leave previous results in place.
      }
    }, []);

    const handleFindQueryChange = useCallback(
      (q: string) => {
        setFindQuery(q);
        findQueryRef.current = q; // searchable immediately, before re-render
        runFind("next", true);
      },
      [runFind],
    );

    const toggleFindOpt = useCallback(
      (key: "caseSensitive" | "wholeWord" | "regex") => {
        const next = { ...findOptsRef.current, [key]: !findOptsRef.current[key] };
        findOptsRef.current = next;
        setFindOpts(next);
        runFind("next", true);
      },
      [runFind],
    );

    const closeFind = useCallback(() => {
      setFindOpen(false);
      setFindResults({ resultIndex: -1, resultCount: 0 });
      backendRef.current?.clearSearch();
      backendRef.current?.focus();
    }, []);

    // ── PTY write path ────────────────────────────────────────────────────
    //
    // Set by the `terminal-exit` handler further down; read by every write so
    // a refused write can say WHY instead of resolving into the void.
    const exitedRef = useRef<{ exitCode: number | null } | null>(null);
    /** The terminal that `exitedRef` speaks of. */
    const exitedTerminalRef = useRef(terminalId);
    // One inline notice per exit — automation that retries a write must not
    // paper the dead pane with duplicate banners.
    const refusalNoticeShownRef = useRef(false);

    // The scrollback cap this pane's backend runs at, and the one place that
    // changes it for a session that is finished but still running.
    const scrollbackCapRef = useRef(LIVE_TERMINAL_SCROLLBACK);
    const applyScrollbackCap = useCallback(() => {
      const backend = backendRef.current;
      if (!backend) return;
      const next = paneScrollbackCap(
        {
          exited: exitedRef.current !== null,
          visible: visibleRef.current,
          finished: terminalFinished(terminalId),
        },
        scrollbackCapRef.current,
        DEAD_TERMINAL_SCROLLBACK,
      );
      if (next === null) return;
      scrollbackCapRef.current = next;
      backend.setScrollback(next);
    }, [terminalId]);

    /**
     * The single write path to this pane's PTY. Every caller — the imperative
     * handle, the UI Bridge `writeToTerminal` / `sendKeys` / `paste` custom
     * actions — goes through it, so none of them can quietly reacquire the
     * `.catch(() => {})` that made a write to a dead terminal look successful.
     *
     * On a refused write it also paints the INLINE RESTART AFFORDANCE into the
     * pane itself: the operator who just clicked Approve-all sees, in the
     * terminal they are looking at, that the input went nowhere and what to do
     * about it.
     */
    const writePty = useCallback(
      async (text: string, source: WriteSource): Promise<TerminalWriteResult> => {
        const exit = exitedRef.current;
        if (exit) {
          if (!refusalNoticeShownRef.current) {
            refusalNoticeShownRef.current = true;
            backendRef.current?.write(
              "\r\n\x1b[33m[input refused \u2014 this process exited with code " +
                (exit.exitCode ?? "unknown") +
                ". Restart the session (zone hover \u2192 Restart, or /restart) to send " +
                "input.]\x1b[0m\r\n",
            );
          }
          return buildWriteFailure(terminalId, exit, null);
        }
        const bytes = encoder.encode(text);
        try {
          await invoke("terminal_write", terminalWriteArgs(terminalId, bytes, source));
          return { success: true, bytes: bytes.length };
        } catch (err) {
          return buildWriteFailure(terminalId, exitedRef.current, err);
        }
      },
      [terminalId],
    );
    // Stable indirection so the UI Bridge registration effect can reach the
    // current writer without taking it as a dependency (that effect tears down
    // and re-registers every element it owns when it re-runs).
    const writePtyRef = useRef(writePty);
    writePtyRef.current = writePty;

    /** This mount's answers to what a program asks the terminal. */
    const answersRef = useRef<TerminalAnswers | null>(null);

    // Expose selection, write, and scrollback API to parent components
    useImperativeHandle(ref, () => ({
      getSelection: () => backendRef.current?.getSelection() ?? "",
      hasSelection: () => backendRef.current?.hasSelection() ?? false,
      writeToTerminal: (text: string, source: WriteSource) => writePtyRef.current(text, source),
      writeToDisplay: (data: string) => {
        const backend = backendRef.current;
        if (backend) answersRef.current?.writeOld(backend, data);
      },
      // The IMPERATIVE handle, not the automation surface: every caller is
      // in-tree and `maxLines` is `number`-typed by tsc, so it needs no runtime
      // guard. It does share the default, so there is exactly one 500 to change.
      //
      // It reads through `scrollbackTail`, the SAME implementation the
      // `getScrollback` custom action calls. It used to carry its own copy of
      // the pre-iter-26 row walk, which spends the window on blank viewport
      // padding — so a 3-line pane in a 34-row viewport answered "" here for
      // any `maxLines` below 34 while the automation surface answered the
      // content. Two readers of one buffer must not disagree about what "the
      // last N lines" means (qontinui-runner#1301 found the same pair as
      // byte-identical copies; main had since fixed only one of them).
      getScrollback: (maxLines = DEFAULT_SCROLLBACK_MAX_LINES) => {
        const backend = backendRef.current;
        if (!backend) return "";
        return scrollbackTail(backend.getBufferLength(), (i) => backend.getBufferLine(i), maxLines);
      },
      scrollToBottom: () => {
        backendRef.current?.scrollToBottom();
      },
      focus: () => {
        backendRef.current?.focus();
      },
    }));

    // Debounced fit — coalesce rapid resize events
    const fitTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
    /**
     * `held` while the pane is filled at the program's size: a fit would turn
     * the lines of the pane and those of the runner's picture differently. `asked`
     * when one came meanwhile.
     */
    const fitRef = useRef({ held: true, asked: false });
    /** How many sizes were sent, and whether a refused one was already made up for. */
    const sizeRef = useRef({ sent: 0, retried: false });
    /** Tell the program the pane's size. If that is refused, `again` runs, but only once. */
    const sendSize = useCallback(
      async ({ cols, rows }: ITerminalBackend, again: () => void) => {
        const sizes = sizeRef.current;
        const sent = ++sizes.sent;
        try {
          await invoke("terminal_resize", { terminalId, cols, rows });
          sizes.retried = false;
        } catch (err) {
          console.warn(`[Terminal ${terminalId}] resize failed:`, err);
          // A later one brings its own size.
          if (sizes.retried || sent !== sizes.sent) return;
          sizes.retried = true;
          again();
        }
      },
      [terminalId],
    );
    const fitTerminal = useCallback(() => {
      if (fitTimerRef.current) clearTimeout(fitTimerRef.current);
      fitTimerRef.current = setTimeout(() => {
        if (fitRef.current.held) {
          fitRef.current.asked = true;
          return;
        }
        const backend = backendRef.current;
        if (!backend || !containerRef.current) return;
        // Skip resize when container is hidden (e.g., compact mode) to avoid
        // resizing the PTY to zero columns which garbles output wrapping.
        const { clientWidth, clientHeight } = containerRef.current;
        if (clientWidth === 0 || clientHeight === 0) return;
        try {
          backend.fit();
          void sendSize(backend, fitTerminal);
        } catch {
          // Container may not be visible yet
        }
      }, 50);
    }, [sendSize]);

    /** What the box over the pane says ({@link PaneNotice}). */
    const [facts, setFacts] = useState(NOTHING_KNOWN);
    /** Raised to build the pane again, as when its page is selected again. */
    const [reloads, setReloads] = useState(0);

    useEffect(() => {
      if (!containerRef.current) return;
      const container = containerRef.current;

      let disposed = false;
      fitRef.current = { held: true, asked: false };
      const disposables: Array<{ dispose(): void }> = [];
      let outputUnsub: (() => void) | null = null;
      let ackTimer: ReturnType<typeof setInterval> | null = null;
      let quietTitleTimer: ReturnType<typeof setInterval> | null = null;
      let observer: ResizeObserver | null = null;
      let paneTierDeclaration: ReturnType<typeof declarePaneTier> | null = null;
      let wheelScrollOverride: ((e: WheelEvent) => void) | null = null;
      let contextMenuCopyPaste: ((e: MouseEvent) => void) | null = null;
      setFacts(NOTHING_KNOWN);
      const note = (change: Partial<PaneFacts>) => {
        if (!disposed) setFacts((known) => ({ ...known, ...change }));
      };
      // Ensure the dev instrumentation hook (window.__qontinuiTerminal) exists
      // so it's discoverable from the console even before any paint fires.
      getTerminalDebug();
      // The pane's view of its output stream lives in `PaneOutputStream`
      // (constructed below, once its write queue exists): the chunks buffered
      // before the backend is ready, the chunks held behind an emission gap,
      // and the offsets that line a ring replay up with the live stream
      // (`replayedThrough`, `writtenThrough`, `nextExpectedOffset`). The Rust
      // reader gates WEBVIEW EMISSION (never the PTY read) on flow-control
      // backpressure, so a renderer that falls behind sees an offset jump; the
      // stream detects it, holds post-gap chunks, and asks `resyncFromRing`
      // to replay the missed slice from the scrollback ring (which also resets
      // the backend's flow-control counters, resuming emission).
      // Phase 3 — render-based flow control. Tracks bytes the backend has
      // actually RENDERED (its `write` completion callback fired), not bytes
      // merely received off the wire, and decides when to ack the Rust reader
      // (every ~AckSize rendered bytes; the floor timer below drains a trailing
      // remainder). This replaces the old 250ms byte-count ack so a burst can't
      // outrun xterm's ~50MB input buffer (which silently drops overflow)
      // before backpressure engages.
      const renderAck = new RenderAckAccumulator();
      // Another window's pane, which may not write to the program, answers
      // nothing, so what it has parsed does not count.
      const ackParsed = (bytesAcked: number) =>
        invoke("terminal_ack", {
          terminalId,
          bytesAcked,
          parsedThrough: isOwnedRef.current ? answers.parsedThrough : undefined,
        });
      /** Tell the runner at once; an ack that is due later would bring it too. */
      const reportParsed = () => {
        ackParsed(0).catch((e) => {
          console.warn(`[Terminal ${terminalId}] terminal_ack (parsed) failed:`, e);
        });
      };
      const answers = new TerminalAnswers(reportParsed);
      answersRef.current = answers;
      const sendAck = (bytes: number) => {
        if (bytes <= 0) return;
        ackParsed(bytes).catch((e) => {
          // The runner still counts these bytes as unacked, and nothing will
          // ack them again: above the Low watermark that can keep a paused
          // gate shut. A resync's ring read resets the counters (and replays
          // anything the gate skipped meanwhile). Not for a pane that is gone
          // or whose process exited, where the ack failing is expected.
          console.warn(`[Terminal ${terminalId}] terminal_ack failed:`, e);
          if (!disposed && !exitedRef.current) void resyncFromRing();
        });
      };
      // Phase 4 — write coalescing. Per `terminal-output` event the chunk is
      // staged in `ackQueue`, which trims it against the ring-replay boundary;
      // a microtask flush concatenates everything staged into a SINGLE
      // `backend.write()`. xterm's own RenderDebouncer then batches one reflow
      // per frame — we add no rAF loop around xterm. The queue owes the runner
      // an ack for every byte it RECEIVED, trimmed prefix included, not just the
      // bytes it wrote: an unacked remainder above the runner's Low watermark
      // wedges a paused emission gate for good (see `ackedWriteQueue.ts`).
      const ackQueue = new AckedWriteQueue(renderAck, sendAck);
      // Shell integration for this mount (`shellIntegrationEvents.ts`). Output
      // this window loses (a chunk dropped while hidden, a ring overrun, a
      // spliced resync) and this mount's end each tell the page's handler the
      // pane's prompt-state marks are no longer current; a loss is reported a
      // second time behind xterm's write queue, which parses asynchronously.
      const shellMarks = shellMarksSink(
        () => onShellIntegrationRef.current,
        (cb) => {
          const b = backendRef.current;
          if (b) b.write(new Uint8Array(0), cb);
          else cb();
        },
      );
      shellMarksRef.current = shellMarks;
      // The hooks close over `paneService` (declared further down). They only
      // run once a chunk arrives, which is after the handler is registered,
      // and that is after `paneService` exists.
      const stream = new PaneOutputStream(ackQueue, {
        isPaused: () => paneService.paused,
        hasBackend: () => backendRef.current !== null,
        noteMissedOutput: (end) => {
          paneService.noteMissedOutput(end);
          shellMarks.outputDropped();
        },
        requestResync: () => void resyncFromRing(),
        scheduleFlush: () => scheduleFlush(),
      });
      /**
       * Wait until this window's `terminal-output` listener is live in the
       * runner, before a reset whose counted bytes must reach this pane. A
       * `false` (its `listen()` failed, and the one retry the wait makes failed
       * too) is logged, never dropped: a reset issued now can count bytes no
       * listener receives.
       */
      const awaitOutputListener = async (why: string): Promise<boolean> => {
        const live = await terminalOutputListening();
        if (!live) {
          console.warn(
            `[Terminal ${terminalId}] terminal-output listener is not live (${why}); bytes counted after the next reset may never be acked`,
          );
          note({ deaf: true });
          const callOff = whenTerminalOutputListening(() => {
            if (disposed) return;
            note({ deaf: false });
            void resyncFromRing();
          });
          disposables.push({ dispose: callOff });
        }
        return live;
      };
      /**
       * `terminal_flow_reset` (acked = sent). Its failure is logged, never
       * swallowed: a reset that did not happen leaves a paused gate paused.
       */
      const flowReset = (why: string) => {
        invoke("terminal_flow_reset", { terminalId }).catch((e) => {
          console.warn(`[Terminal ${terminalId}] terminal_flow_reset (${why}) failed:`, e);
        });
      };
      let flushScheduled = false;
      const flushCoalesced = () => {
        flushScheduled = false;
        if (ackQueue.isEmpty) return;
        const b = backendRef.current;
        try {
          ackQueue.flush(
            b && {
              // Times each coalesced write for the transport stats; the
              // queue still owns the write and its ack.
              write: (coalesced, onRendered) => {
                const writeStart = transportClockStart();
                answers.writeNew(b, coalesced, stream.writtenThrough, () => {
                  noteWriteRendered(writeStart, coalesced.length);
                  onRendered();
                });
              },
            },
          );
        } catch (e) {
          // The queue already settled the ack the failed write's render
          // callback would have sent, so backpressure can't wedge on it.
          console.error(`[Terminal ${terminalId}] write error:`, e);
        }
      };
      const scheduleFlush = () => {
        if (flushScheduled) return;
        flushScheduled = true;
        queueMicrotask(flushCoalesced);
      };
      /**
       * Paint the runner's `GridSnapshot` into the backend, once per mount, when
       * the pane's own terminal cannot know the whole picture
       * (`PaneOutputStream.knowsPicture`).
       *
       * The title is reported even when the paint is skipped.
       */
      const bootstrapPaint = (
        snapshot: GridSnapshot,
        reason: PaintGridLogEntry["reason"],
        allowPaint = true,
      ): boolean => {
        const b = backendRef.current;
        if (!b) return false;
        if (allowPaint) {
          paintGrid(b, snapshot);
        }
        reportTitleFromSnapshot(snapshot.title);
        recordPaintGrid({
          terminalId,
          reason,
          altScreen: snapshot.alt_screen === true,
          applied: allowPaint,
          bytesWritten: bytesReceivedRef.current,
          ts: Date.now(),
        });
        return allowPaint;
      };

      /**
       * Emit `onTitleChange` if the snapshot's OSC 0/2 title is non-empty AND
       * differs from the last reported value. Called from the bootstrap paint
       * and from the ack-timer title poll so the latest title from the Rust
       * grid flows up to the tab title without spamming the callback.
       */
      const reportTitleFromSnapshot = (title: string | undefined | null) => {
        if (!title) return;
        if (title === lastTitleRef.current) return;
        lastTitleRef.current = title;
        try {
          onTitleChangeRef.current?.(title);
        } catch (e) {
          console.warn(`[Terminal ${terminalId}] onTitleChange handler error:`, e);
        }
      };

      const fetchGrid = (resetFlowControl: boolean) =>
        invoke<GridAnswer>("terminal_get_grid", { terminalId, resetFlowControl });
      /**
       * Show what the grid's answer shows, while live chunks are held. The pane
       * may be hidden by now.
       */
      const showGrid = async (
        answer: GridAnswer | undefined,
        reason: PaintGridLogEntry["reason"],
        plan: () => MountBootstrapPlan,
      ): Promise<GridPaint> => {
        const shown = answer?.data;
        const b = backendRef.current;
        if (!shown || disposed || !b) return NOT_PAINTED;
        // The snapshot and the output behind it have the size of the program's
        // terminal. The pane has another one when its history could not be read,
        // or when that size has just changed.
        if (b.cols !== shown.cols || b.rows !== shown.rows) {
          await allParsed(b);
          if (!disposed) b.resize(shown.cols, shown.rows);
        }
        // What the snapshot shows of the output goes in FIRST, so the paint
        // lands on top of it.
        const offset = shown.stream_offset;
        const { lost } =
          offset !== undefined && !disposed
            ? await ringResync.writeThrough(offset, shown)
            : { lost: false };
        // Asked behind the waits: a pane hidden meanwhile has started dropping
        // chunks, so the paint is no longer safe. Behind lost output it has to come.
        if (!answer.success || disposed || (!lost && !plan().paint)) return NOT_PAINTED;
        paintOwed = false;
        // Not from a snapshot that does not say what it shows: what follows it
        // could then be applied twice.
        const painted = bootstrapPaint(
          shown,
          reason,
          offset !== undefined && !stream.knowsPicture(offset, shown.alt_since),
        );
        return { painted, offset };
      };
      /**
       * Whatever came of the paint, the held chunks go out now. On reconnect,
       * the bytes the runner sent between the mount ring read and the attach
       * reached no handler; the snapshot's reset covered them. In front of a
       * paint they came from the ring. Without one a resync replays them, unless
       * the snapshot proves there were none.
       */
      const settlePaint = (gridPaint: GridPaint) => {
        const { behind, skipped } = stream.paintSettled(gridPaint.painted, gridPaint.offset);
        // Bytes the paint showed but this pane never parsed (the ring could not
        // be read): their marks (a 633;C among them) are lost, so the replay's
        // are not current.
        if (skipped > 0) shellMarks.outputLost();
        if (behind > 0) {
          console.warn(
            `[Terminal ${terminalId}] grid paint is ${behind} bytes behind what the pane has; replaying them from the paint`,
          );
        }
      };
      /** The mount has filled the pane; before that, its own paint shows the picture. */
      let filled = false;
      /** The pane was never compared with the grid, because it was hidden. */
      let paintOwed = true;
      /** What the pane shows is being replaced. */
      let painting = false;
      /** The mount is through. */
      let ready = false;
      /** Let the fits go on once nothing fills the pane any more. */
      const releaseFit = () => {
        // By now the hold belongs to the next mount.
        if (disposed || !ready || painting || stream.resyncInFlight) return;
        const { asked } = fitRef.current;
        fitRef.current = { held: false, asked: false };
        if (asked) fitTerminal();
      };
      /** A resync holds the fits, but not for ever: its ring may never come. */
      let resyncHold: ReturnType<typeof setTimeout> | undefined;
      const resyncBegan = () => {
        fitRef.current.held = true;
        clearTimeout(resyncHold);
        resyncHold = setTimeout(() => {
          if (disposed || !ready || painting) return;
          fitRef.current.held = false;
          if (fitRef.current.asked) fitTerminal();
        }, PICTURE_WAIT_MS);
      };
      const resyncEnded = () => {
        if (stream.resyncInFlight) return;
        clearTimeout(resyncHold);
        releaseFit();
      };
      const beginPaint = () => {
        painting = true;
        fitRef.current.held = true;
        stream.holdForPaint();
      };
      /** However it went. The pane's own size comes last, as when it is mounted. */
      const endPaint = (gridPaint: GridPaint) => {
        painting = false;
        if (disposed) return;
        fitRef.current.asked = true;
        settlePaint(gridPaint);
        releaseFit();
      };
      /** Nothing is dropped any more: a hidden pane drops output, but not once there is none. */
      const dropsNothing = () => visibleRef.current || exitedRef.current !== null;
      const mayPaint = () =>
        filled && !stream.isWithoutHistory && dropsNothing() && backendRef.current !== null;
      /**
       * Show the grid's picture again: output of a pane that was filled is lost,
       * or a pane that was mounted hidden is shown.
       */
      const paintAgain = async () => {
        const b = backendRef.current;
        if (!b || painting) return;
        beginPaint();
        // What it dropped while it was hidden comes in front of the paint.
        const plan = () => ({ resize: false, paint: dropsNothing() });
        let gridPaint = NOT_PAINTED;
        try {
          // An answer that comes later is not looked at, and asking changed nothing.
          const answer = await withTimeout(
            fetchGrid(false),
            PICTURE_WAIT_MS,
            "the picture of the runner",
          );
          await stream.receivedThrough(answer.data?.stream_offset);
          gridPaint = await showGrid(answer, "overrun", plan);
        } catch (err) {
          console.warn(`[Terminal ${terminalId}] grid paint of a filled pane failed:`, err);
        }
        if (gridPaint === NOT_PAINTED && !disposed) {
          paintOwed = true;
          ringResync.paintFailed();
        }
        endPaint(gridPaint);
      };

      // Mid-session recovery for a webview-emission gap, and the reveal
      // catch-up: see `ringResync.ts`.
      const ringResync = new RingResync(stream, {
        isDisposed: () => disposed,
        backend: () => {
          const b = backendRef.current;
          return b
            ? {
                readScrollbackRing: async () => {
                  const ring = await b.readScrollbackRing(terminalId);
                  answers.parsedBefore(ring?.parsedThrough);
                  // Its event may have come while this window heard none.
                  if (ring?.ended) void programEnded(ring.ended.exitCode, ring.endOffset);
                  return ring;
                },
                write: (data, from) =>
                  typeof data === "string" || from === undefined
                    ? b.write(data)
                    : answers.writeOutput(b, data, from),
                screen: async () => {
                  await allParsed(b);
                  const { rows, cursorRow } = b;
                  const top = b.getBufferLength() - rows;
                  let usedRows = rows;
                  while (usedRows > 0 && !b.getBufferLine(top + usedRows - 1)) usedRows--;
                  return { rows, cursorRow, usedRows };
                },
              }
            : null;
        },
        noteRingReplay: (ringBytes, sliceBytes) => {
          noteRingReplay(ringBytes, sliceBytes);
          // All there is, in a pane that could not read it before.
          if (ringBytes > 0 && sliceBytes === ringBytes) note({ history: "expected" });
        },
        noteResynced: (through) => paneService.noteResynced(through),
        noteResyncFailed: () => paneService.noteResyncFailed(),
        outputLost: () => shellMarks.outputLost(),
        began: resyncBegan,
        ended: resyncEnded,
        mayPaint,
        pictureLost: () => void paintAgain(),
        flushStaged: () => flushCoalesced(),
        flowReset,
        warn: (message, error) =>
          error === undefined
            ? console.warn(`[Terminal ${terminalId}] ${message}`)
            : console.warn(`[Terminal ${terminalId}] ${message}:`, error),
      });
      const resyncFromRing = () => ringResync.run();

      // ── Visibility tier (Phase 2 / A4) ──────────────────────────────────
      // Everything a pane costs while the operator cannot see it lives behind
      // this service: the 250ms ack-floor timer (which also carries the
      // every-4th-tick `terminal_grid_text` title poll), the ResizeObserver,
      // and the xterm parse/write of every chunk. Hidden ⇒ all three stop and
      // the page tap takes over acking; visible again ⇒ they restart and the
      // ring replays whatever was missed.
      // The lightweight title poll (Phase 2 of the rendering-robustness plan):
      // title reporting used to ride on the retired periodic idle paint. Only
      // when there is an `onTitleChange` consumer do we fetch the cheap text
      // snapshot (`terminal_grid_text` does NOT clone the cell buffer, unlike
      // `terminal_get_grid`) and report any new OSC 0/2 title.
      // `reportTitleFromSnapshot` already dedups against the last value, so
      // unchanged titles are free.
      const pollTitle = () => {
        if (!onTitleChangeRef.current) return;
        invoke<{ success: boolean; data: { title?: string | null } | null }>("terminal_grid_text", {
          terminalId,
        })
          .then((r) => {
            if (!disposed && r.success && r.data) {
              reportTitleFromSnapshot(r.data.title);
            }
          })
          .catch(() => {
            /* title poll best-effort; ignore failures */
          });
      };
      let titlePollTick = 0;
      const startAckTimer = () => {
        if (ackTimer) return;
        // Flow control floor + title poll. The primary ack is RENDER-based
        // (Phase 3): the coalesced write's completion callback acks every
        // ~AckSize rendered bytes. This timer is the floor — it drains a
        // trailing sub-AckSize remainder so the last bytes of a burst still
        // ack and the Rust reader resumes even when no further output arrives
        // to trip the AckSize threshold. It carries the title poll every 4th
        // tick (~1 Hz).
        ackTimer = setInterval(() => {
          // Drain any rendered-but-sub-AckSize remainder.
          sendAck(renderAck.flush());

          titlePollTick = (titlePollTick + 1) % 4;
          if (titlePollTick === 0) pollTitle();
        }, ACK_FLOOR_INTERVAL_MS);
      };
      const stopAckTimer = () => {
        if (!ackTimer) return;
        clearInterval(ackTimer);
        ackTimer = null;
      };
      const startObserver = () => {
        if (observer) return;
        observer = new ResizeObserver(() => fitTerminal());
        observer.observe(container);
      };
      const stopObserver = () => {
        observer?.disconnect();
        observer = null;
      };
      // A hidden pane keeps a HALF-RATE title poll and nothing else. The tab
      // title is the one operator-visible signal a parked or compacted pane
      // still owns — state chips and sparklines are fed by the page tap, but
      // `onTitleChange` has no other source, so killing this outright would
      // freeze the titles of every unassigned tab and every compact zone card
      // at whatever they were when the pane mounted.
      const startQuietTitleTimer = () => {
        if (quietTitleTimer) return;
        quietTitleTimer = setInterval(pollTitle, QUIET_TITLE_POLL_INTERVAL_MS);
      };
      const stopQuietTitleTimer = () => {
        if (!quietTitleTimer) return;
        clearInterval(quietTitleTimer);
        quietTitleTimer = null;
      };

      const paneService = new PaneVisibilityService(
        {
          enterActiveTier: () => {
            startObserver();
            startAckTimer();
            if (paintOwed && !stream.hasBeginning && mayPaint()) void paintAgain();
          },
          leaveActiveTier: () => {
            stopAckTimer();
            stopObserver();
          },
          enterQuietTier: startQuietTitleTimer,
          leaveQuietTier: stopQuietTitleTimer,
          flushAck: () => sendAck(renderAck.flush()),
          refit: () => {
            // Schedule after layout so the container has actual dimensions.
            setTimeout(() => {
              if (disposed) return;
              fitTerminal();
              backendRef.current?.focus();
            }, 16);
          },
          resync: () => {
            void resyncFromRing();
          },
          // Phase 5 — tell the runner what this pane is worth. `null` on
          // unmount drops the declaration; with no pane anywhere declaring it,
          // the reconciler pushes `unwatched`, for which the runner stops
          // emitting `terminal-output` altogether — unless the operator has
          // given that tier a cadence via `unwatched_flush_interval_ms`.
          setVisibilityTier: (tier) => {
            if (tier === null) {
              paneTierDeclaration?.release();
              paneTierDeclaration = null;
            } else if (paneTierDeclaration) {
              paneTierDeclaration.update(tier);
            } else {
              paneTierDeclaration = declarePaneTier(terminalId, tier);
            }
          },
        },
        visibleRef.current,
      );
      paneServiceRef.current = paneService;

      /**
       * The per-terminal `terminal-output` handler. Registered with the
       * window's single demuxed listener (Phase 2 / A3), so it is called only
       * for THIS terminal's chunks — the id filter no longer runs after an
       * IPC deserialize + dispatch that every mounted pane paid.
       */
      const handleOutputPayload = (payload: TerminalOutputPayload) => {
        // Routing, gap detection, trimming and acking all live in
        // `PaneOutputStream` / `AckedWriteQueue` (leaf modules, unit-tested).
        // Nothing here writes to the backend: every received byte has to go
        // through the acked queue, or the runner's emission gate wedges.
        // Session-state tracking is fed by the page-level tap in
        // `TerminalSessionContext`, independently of this pane.
        const decodeStart = transportClockStart();
        const chunk = decodeOutputPayload(payload);
        noteDecode("pane", decodeStart, chunk.bytes.length);
        const route = stream.receive(chunk);
        if (route !== "buffer" && route !== "discard") {
          bytesReceivedRef.current += chunk.bytes.length;
        }
      };

      /** Where the output of the ended program ended. */
      let outputEnd = 0;
      let endShown = false;
      /** Waits until no mount, resync or paint is under way, but not for ever. */
      const atRest = async () => {
        const busy = () => !ready || stream.resyncInFlight || painting;
        for (let look = 0; look < EXIT_LOOKS && !disposed && busy(); look++) {
          await new Promise((resolve) => setTimeout(resolve, EXIT_LOOK_MS));
        }
      };
      /**
       * Say that the program has ended, behind the last line it printed. What the
       * pane lacks of its output, because it was hidden or the runner skipped it,
       * comes first. Called again when the mount is through.
       */
      const showEnd = async () => {
        await atRest();
        if (stream.writtenThrough < outputEnd && ready) {
          void resyncFromRing();
          await atRest();
        }
        if (paintOwed && !stream.hasBeginning && mayPaint()) {
          void paintAgain();
          await atRest();
        }
        const b = backendRef.current;
        if (!ready || disposed || endShown || !b) return;
        endShown = true;
        flushCoalesced();
        const code = exitedRef.current?.exitCode ?? "unknown";
        b.write(`\r\n\x1b[90m[Process exited with code ${code}]\x1b[0m\r\n`);
        // Release the memory held by this now-dead pane. It will never emit
        // more output, so trim its scrollback to the tail — this is the
        // accumulator behind the WebView2 "out of memory" crash when many
        // finished sessions stay mounted. See DEAD_TERMINAL_SCROLLBACK.
        b.setScrollback(DEAD_TERMINAL_SCROLLBACK);
        scrollbackCapRef.current = DEAD_TERMINAL_SCROLLBACK;
      };
      /** The runner says that the program has ended: by the event, or with the ring. */
      const programEnded = async (exitCode: number | null, endOffset = 0) => {
        // A pane can be told about its exit TWICE, and that is by design on
        // the Rust side: the waiter thread announces "the child process
        // ended", and `close_with_deadline` announces "the session is gone"
        // — two different facts, and the webview needs both, because only
        // the second one arrives after `terminal_list` has stopped listing
        // the terminal (see `terminal::exit_notice`). Only the FIRST is
        // news to this pane, though: repeating the notice would print a
        // second "[Process exited]" line and re-trim a scrollback that is
        // already trimmed.
        outputEnd = Math.max(outputEnd, endOffset);
        if (exitedRef.current) return;
        // Record it BEFORE painting: every write path reads this to refuse
        // (and explain) instead of resolving into a dead PTY.
        exitedRef.current = { exitCode };
        refusalNoticeShownRef.current = false;
        await showEnd();
        // The page is told in any case: also by a pane that is never filled, or gone.
        onExitRef.current?.(exitCode);
      };
      // Process-exit handler — demuxed alongside `terminal-output`, so a
      // window installs one `terminal-exit` listener no matter how many
      // panes are mounted. Runs in every visibility tier: a hidden pane
      // must still record the exit and release its scrollback. Registered
      // before any await, since nothing repeats an exit that no pane heard.
      // What is known about the end survives when the pane is built again: a
      // restart allocates a NEW terminal id, so this one does not come back.
      if (exitedTerminalRef.current !== terminalId) {
        exitedTerminalRef.current = terminalId;
        exitedRef.current = null;
      }
      refusalNoticeShownRef.current = false;
      const exitUnsub = registerTerminalExitHandler(
        terminalId,
        (payload) => void programEnded(payload.exitCode ?? null, payload.endOffset),
      );

      // Cold-mount path: register the output handler IMMEDIATELY — before any
      // awaits — so we don't lose bytes during the backend's async init.
      // Registration is synchronous (the window's listener is already live, or
      // is installed by this call), so unlike the old per-instance
      // `await listen(...)` there is no attach window at all. Bytes arriving
      // before the backend is ready are buffered by `PaneOutputStream` and
      // drained (`stream.drainPending()`) once it is.
      //
      // Reconnect path (Layer 4 polish): the PTY survived the page reload and
      // the Rust grid already holds the full state. Live bytes during the
      // catch-up window would race with paintGrid, so we DEFER the handler
      // registration until after the bootstrap paintGrid resolves. See
      // `plans/terminal-grid-bootstrap-redesign.md` Layer 4.
      if (!isReconnecting) {
        outputUnsub = registerTerminalOutputHandler(terminalId, handleOutputPayload);
      }

      // Remote tab, Phase 5 lazy scrollback: `RemoteTabControls` fetched the
      // part of the TARGET's ring the attach did not ship and raises it here.
      // Earlier bytes cannot be prepended to a running byte stream, so the
      // pane is re-rendered in one pass: read the LOCAL ring first (its end is
      // the new stream anchor), hold live chunks, and once the pane has parsed
      // what it was given, reset it, write the history and write the ring.
      // (What still waits in xterm's queue survives a reset, and would appear
      // twice.) `writtenThrough` / `nextExpectedOffset` are set to the ring's
      // end (not max'd): a live chunk the pane wrote after the ring was read is
      // wiped with the old buffer, and a resync brings it back.
      const onRemoteHistory = (ev: Event) => {
        const detail = (ev as CustomEvent<RemoteHistoryDetail>).detail;
        if (!detail || detail.terminalId !== terminalId) return;
        const b = backendRef.current;
        if (!b || !ready || painting || stream.isWithoutHistory || disposed) {
          detail.report?.({ rendered: false, reason: "the pane is being filled" });
          return;
        }
        if (stream.resyncInFlight) {
          console.warn(
            `[Terminal ${terminalId}] earlier-output render skipped: a ring resync is in flight`,
          );
          detail.report?.({ rendered: false, reason: "a scrollback resync is in flight" });
          return;
        }
        void (async () => {
          let ring: ScrollbackRingWindow | null = null;
          try {
            ring = await b.readScrollbackRing(terminalId);
          } catch (e) {
            console.warn(`[Terminal ${terminalId}] earlier-output ring read failed:`, e);
          }
          if (disposed || backendRef.current !== b) return;
          // The reset is only safe when the ring read gave us something to
          // re-anchor on. Without it, `reset()` would wipe everything the
          // operator is looking at while `writtenThrough` / `replayedThrough`
          // / `nextExpectedOffset` still claimed those bytes were written —
          // so the next live chunk would arrive at exactly
          // `nextExpectedOffset`, `isEmissionGap` would be false, no resync
          // would fire, and `trimReplayedChunk` would drop anything below the
          // stale `replayedThrough`. That is history, a silent hole, then new
          // output, with no marker and no way back. Refusing to render the
          // earlier output is the strictly better failure: the pane keeps what
          // it has and the operator can click again.
          if (!ring || ring.bytes.length === 0) {
            console.warn(
              `[Terminal ${terminalId}] earlier-output render skipped: the local ring read ` +
                `returned nothing, so there is no anchor to re-render against`,
            );
            detail.report?.({
              rendered: false,
              reason: "the pane's own scrollback could not be read back",
            });
            return;
          }
          if (stream.resyncInFlight || painting) {
            detail.report?.({ rendered: false, reason: "a scrollback resync is in flight" });
            return;
          }
          beginPaint();
          try {
            flushCoalesced();
            await allParsed(b);
            if (disposed) return;
            const wiped = stream.writtenThrough > ring.endOffset;
            b.reset();
            // A reset leaves a sequence or character open that was cut in two.
            b.write(CANCEL);
            answers.writeOld(b, detail.bytes);
            answers.parsedBefore(ring.parsedThrough);
            answers.writeOutput(b, ring.bytes, ring.startOffset);
            noteRingReplay(ring.bytes.length, ring.bytes.length);
            stream.reanchor(ring.endOffset, ring.startOffset);
            if (wiped) stream.resyncOncePainted();
          } finally {
            endPaint(NOT_PAINTED);
          }
          if (endShown) {
            endShown = false;
            void showEnd();
          }
          detail.report?.({ rendered: true, bytes: detail.bytes.length });
        })();
      };
      window.addEventListener(REMOTE_HISTORY_EVENT, onRemoteHistory);

      // Async init because backend creation may require WASM loading
      (async () => {
        const backend = await createTerminalBackend(backendType, {
          ...TERMINAL_OPTIONS,
          gpuAcceleration,
          // Pane identity for the WebGL context LRU (A9) — at most 8 panes
          // hold a GL context, the rest render on Canvas.
          instanceKey: terminalId,
        });
        if (disposed) {
          backend.dispose();
          return;
        }

        backendRef.current = backend;
        // A fresh backend starts at the live cap, whatever this pane had.
        scrollbackCapRef.current = LIVE_TERMINAL_SCROLLBACK;

        // OSC 633 shell integration. Registered BEFORE anything is written, in
        // replay mode: the mount's ring replay (and the chunks drained behind
        // it) are parsed only for their prompt-state marks, summarised once
        // that parse is done (`endReplay`, below) — the ring is contiguous with
        // the live stream, so its last 633;A/C is current. Its E/D/cwd are
        // history and are not re-reported.
        disposables.push(backend.onOsc633((data) => shellMarks.osc633(data)));
        shellMarks.beginReplay();

        // Register file path link provider (backend-agnostic)
        disposables.push(
          backend.registerLinkProvider(
            new FilePathLinkProvider((line) => backend.getBufferLine(line)),
          ),
        );

        // Open terminal in container
        backend.open(container);

        /**
         * The runner's ring of past output. A refused read is repeated once.
         * `null`: it cannot be had, and the pane says so.
         */
        const readHistory = async (): Promise<ScrollbackRingWindow | null> => {
          let why: unknown = new Error("the runner answered without data");
          for (let attempt = 0; attempt < 2 && !disposed; attempt++) {
            try {
              const ring = await backend.readScrollbackRing(terminalId);
              if (ring) return ring;
              break;
            } catch (e) {
              why = e;
            }
          }
          if (!disposed) {
            console.warn(`[Terminal ${terminalId}] reading the scrollback failed:`, why);
            note({ history: "missing", historyError: describeThrown(why, "no reason given") });
          }
          return null;
        };
        /** Write the whole ring into the empty pane. Resolves once it is parsed. */
        const writeHistory = async (ring: ScrollbackRingWindow) => {
          if (ring.ended) void programEnded(ring.ended.exitCode, ring.endOffset);
          answers.parsedBefore(ring.parsedThrough);
          await replayRing(
            backend,
            ring,
            () => disposed,
            (bytes, from) =>
              new Promise((resolve) => answers.writeOutput(backend, bytes, from, resolve)),
          );
          if (disposed) return;
          reportParsed();
          if (ring.bytes.length > 0) noteRingReplay(ring.bytes.length, ring.bytes.length);
        };
        /**
         * The history that was late has come, or cannot be had. It goes in front of
         * what the pane shows by now, so the pane is filled once more, from the start.
         */
        const fillLate = async (ring: ScrollbackRingWindow | null) => {
          if (disposed) return;
          beginPaint();
          try {
            flushCoalesced();
            await allParsed(backend);
            if (disposed) return;
            if (ring) {
              backend.reset();
              backend.write(CANCEL);
              shellMarks.beginReplay();
              try {
                await writeHistory(ring);
              } catch (e) {
                console.warn(`[Terminal ${terminalId}] scrollback replay failed:`, e);
              }
              if (disposed) return;
              backend.write(new Uint8Array(0), () => shellMarks.endReplay());
              // What the pane wrote behind the ring is gone with the rest.
              if (stream.writtenThrough > ring.endOffset) stream.resyncOncePainted();
              stream.reanchor(ring.endOffset, ring.startOffset);
              note({ history: "expected" });
            }
            stream.historySettled();
          } finally {
            if (!disposed && mayPaint()) {
              painting = false;
              await paintAgain();
            } else {
              endPaint(NOT_PAINTED);
            }
          }
          if (disposed) return;
          if (ring && endShown) {
            endShown = false;
            void showEnd();
          }
        };

        // Style viewport scrollbar to match the runner's dark theme
        const viewport = backend.getViewportElement();
        if (viewport) {
          viewport.classList.add("scrollbar-dark");
        }

        // Shift+wheel → always scroll the local scrollback, even when the
        // foreground program has captured the wheel via a mouse-tracking mode
        // (DECSET 1000/1002/1003). xterm.js sets `handleMouseWheel: false` in
        // that state and forwards the wheel to the app, so a plain wheel can't
        // scroll the buffer; its `attachCustomWheelEventHandler` is also
        // bypassed once mouse mode is on. We intercept on the container in the
        // CAPTURE phase (before xterm's own bubble-phase listeners on the
        // viewport/screen) and, only when Shift is held, take the event over.
        // Un-modified wheel events are left untouched so the app keeps its
        // mouse interaction — matching the Konsole / GNOME Terminal / Windows
        // Terminal "Shift bypasses application mouse reporting" convention.
        wheelScrollOverride = (e: WheelEvent) => {
          if (!e.shiftKey) return;
          const b = backendRef.current;
          if (!b) return;
          // Take over: stop xterm (and the app) from also seeing this wheel.
          e.preventDefault();
          e.stopImmediatePropagation();
          wheelScrollAccumRef.current += wheelToLineDelta(e, b.rows, DEFAULT_CELL_HEIGHT_PX);
          const whole = Math.trunc(wheelScrollAccumRef.current);
          if (whole !== 0) {
            wheelScrollAccumRef.current -= whole;
            b.scrollLines(whole);
          }
        };
        container.addEventListener("wheel", wheelScrollOverride, {
          capture: true,
          passive: false,
        });

        // Track selection changes for parent components
        disposables.push(
          backend.onSelectionChange(() => {
            onSelectionChangeRef.current?.(backend.hasSelection());
          }),
        );

        // Find-in-terminal match counts → TerminalFindBar ("k of n").
        disposables.push(
          backend.onSearchResults((results) => {
            setFindResults(results);
          }),
        );

        // Handle Ctrl+C copy (when text is selected) and Ctrl+V paste through
        // the clipboard API manually rather than relying on the webview's
        // clipboard events reaching xterm.js.
        backend.attachCustomKeyEventHandler((event) => {
          // Ctrl+C: copy selected text, or pass through as SIGINT when nothing selected
          if (event.type === "keydown" && event.key === "c" && event.ctrlKey && !event.shiftKey) {
            if (backend.hasSelection()) {
              // Native clipboard write (see writeClipboard) — navigator.clipboard
              // silently fails in the webview when unfocused, which is why copy
              // "often didn't work".
              void writeClipboard(backend.getSelection());
              return false; // prevent terminal from sending SIGINT
            }
            // No selection → let Ctrl+C pass through as SIGINT
          }

          // Ctrl+Shift+C: conventional terminal "copy" shortcut. Previously
          // unhandled, so users relying on it got nothing on the clipboard.
          // Copy the selection (if any) and swallow the key either way — it has
          // no other meaning inside a terminal.
          if (
            event.type === "keydown" &&
            event.key.toLowerCase() === "c" &&
            event.ctrlKey &&
            event.shiftKey
          ) {
            if (backend.hasSelection()) {
              void writeClipboard(backend.getSelection());
            }
            return false;
          }

          // Ctrl/Cmd+V: `claimPasteChord` cancels the keystroke's default action
          // so the webview fires no native `paste` event — xterm's own textarea
          // listener would otherwise write the same text a second time (see
          // `pasteChord.ts`).
          if (claimPasteChord(event)) {
            // Judged now, while the chord is being handled: the clipboard
            // read awaits, and a gesture landing during it must not decide
            // who pasted (`terminalWrite.ts`).
            const verdict = takeSourceVerdict("keyboard");
            readClipboard()
              .then((text) => {
                if (text) {
                  // Write directly to PTY. Run the clipboard text through the
                  // same bracketed-paste + newline normalization xterm's own
                  // paste would apply — a raw write breaks multi-line paste
                  // into TUIs that enable bracketed paste mode (Claude Code,
                  // vim, fzf). See `preparePaste.ts`.
                  const prepared = preparePasteData(text, backend.bracketedPasteMode);
                  const bytes = encoder.encode(prepared);
                  invoke("terminal_write", terminalWriteArgs(terminalId, bytes, verdict)).catch(
                    () => {},
                  );
                }
              })
              .catch((err: unknown) => {
                // The keystroke was cancelled, so no native paste follows: a
                // rejected read is a paste that did not happen. Say so.
                console.warn("[terminal] Ctrl+V clipboard read failed; nothing pasted", err);
              });
            return false; // prevent terminal default handling
          }

          // VS Code-parity find: Ctrl+F opens the find bar; F3 / Shift+F3
          // jump to the next/previous match (opening the bar if needed).
          // Swallowed so the keys never reach the PTY — Ctrl+F would
          // otherwise be forward-char in readline/PSReadLine.
          if (
            event.type === "keydown" &&
            (event.ctrlKey || event.metaKey) &&
            !event.altKey &&
            !event.shiftKey &&
            event.key.toLowerCase() === "f"
          ) {
            event.preventDefault();
            setFindOpen(true);
            setFindFocusSeq((s) => s + 1);
            return false;
          }
          if (
            event.type === "keydown" &&
            event.key === "F3" &&
            !event.ctrlKey &&
            !event.altKey &&
            !event.metaKey
          ) {
            event.preventDefault();
            setFindOpen(true);
            if (findQueryRef.current) {
              runFind(event.shiftKey ? "prev" : "next");
            } else {
              setFindFocusSeq((s) => s + 1);
            }
            return false;
          }

          // VS Code-parity scrollback navigation: Shift+PageUp/PageDown,
          // Ctrl+Alt+PageUp/PageDown, Ctrl+Home/End, Ctrl+Up/Down (prev/next
          // command via OSC 633;A marks). Scroll the focused terminal locally
          // and swallow the key so it isn't forwarded to the PTY (xterm
          // doesn't preventDefault on a `false` return, so we do it here to
          // also stop any browser-default scroll/caret motion).
          if (event.type === "keydown") {
            const action = matchScrollShortcut(event);
            if (action) {
              event.preventDefault();
              switch (action.kind) {
                case "lines":
                  backend.scrollLines(action.amount);
                  break;
                case "pages":
                  backend.scrollPages(action.amount);
                  break;
                case "top":
                  backend.scrollToTop();
                  break;
                case "bottom":
                  backend.scrollToBottom();
                  break;
                case "prevCommand":
                  backend.scrollToPreviousCommand();
                  break;
                case "nextCommand":
                  backend.scrollToNextCommand();
                  break;
              }
              return false;
            }
          }
          return true;
        });

        // Right-click copy/paste (VS Code `terminal.integrated.rightClickBehavior:
        // "copyPaste"` parity): with a selection, right-click copies it (and
        // clears the highlight as feedback); with no selection, it pastes the
        // clipboard. We preventDefault + stopPropagation so neither the WebView2
        // context menu nor the enclosing zone's `onContextMenu` (which opens the
        // zone menu) fires — inside the terminal body, right-click belongs to
        // copy/paste.
        contextMenuCopyPaste = (e: MouseEvent) => {
          const b = backendRef.current;
          if (!b) return;
          e.preventDefault();
          e.stopPropagation();
          if (b.hasSelection()) {
            const selection = b.getSelection();
            if (selection) {
              // Native clipboard write (see writeClipboard). Only clear the
              // highlight once the copy actually succeeds, so a failed write
              // doesn't also lose the user's selection.
              void writeClipboard(selection).then((copied) => {
                if (copied) b.clearSelection();
              });
            }
            return;
          }
          // No selection → paste, mirroring the Ctrl+V path (bracketed-paste +
          // newline normalization; see `preparePaste.ts`), and judged now for
          // the same reason.
          const verdict = takeSourceVerdict("keyboard");
          readClipboard()
            .then((text) => {
              if (!text) return;
              const prepared = preparePasteData(text, b.bracketedPasteMode);
              const bytes = encoder.encode(prepared);
              invoke("terminal_write", terminalWriteArgs(terminalId, bytes, verdict)).catch(
                () => {},
              );
            })
            .catch((err: unknown) => {
              // contextmenu is preventDefaulted above, so no native paste
              // follows: a rejected read is a paste that did not happen.
              console.warn("[terminal] right-click clipboard read failed; nothing pasted", err);
            });
        };
        container.addEventListener("contextmenu", contextMenuCopyPaste);

        // Forward user input to PTY + track first input line for auto-naming
        // + emit every non-empty line to `onUserInputLine` for mid-session
        // probes. The accumulator logic lives in the pure `consumeInputChunk`
        // helper in `./consumeInputChunk.ts` (a leaf module — kept separate
        // so vitest tests don't pull in xterm.js's canvas addon).
        disposables.push(
          backend.onData((data) => {
            if (answers.drops(data)) return;
            const result = consumeInputChunk(
              data,
              inputAccumulatorRef.current,
              firstInputReportedRef.current,
            );
            inputAccumulatorRef.current = result.accum;
            // First-input gate: fires at most once per session.
            if (result.firstInputLineIfAny !== undefined) {
              firstInputReportedRef.current = true;
              onFirstInputRef.current?.(result.firstInputLineIfAny);
            }
            // Per-line callback: fires for EVERY non-empty newline-terminated
            // line, ungated. Consumer (e.g. useMidSessionProbe) applies its
            // own gates.
            const perLine = onUserInputLineRef.current;
            if (perLine) {
              for (const line of result.lines) {
                perLine(line);
              }
            }

            if (!isOwnedRef.current) return; // owner-gated stdin (Phase 1)
            const bytes = encoder.encode(data);
            invoke("terminal_write", terminalWriteArgs(terminalId, bytes, "keyboard")).catch(
              () => {},
            );
          }),
        );

        // Forward binary data (e.g. paste with special chars)
        disposables.push(
          backend.onBinary((data) => {
            if (!isOwnedRef.current) return; // owner-gated stdin (Phase 1)
            const bytes = new Uint8Array(data.length);
            for (let i = 0; i < data.length; i++) {
              bytes[i] = data.charCodeAt(i);
            }
            invoke("terminal_write", terminalWriteArgs(terminalId, bytes, "keyboard")).catch(
              () => {},
            );
          }),
        );

        // ── Filling the pane ──
        //   1. Replay the runner's ring of past output, at the sizes it was
        //      written for: anything shown above it has to be written at the
        //      first of them. What a pane parsed before is not answered again
        //      (`answers`). Live chunks that arrived meanwhile were buffered by
        //      `stream` and follow right behind it. If the ring takes too long,
        //      the pane goes on with what it hears, without a picture, and
        //      `fillLate` starts over when it comes.
        //   2. Hold live chunks, fetch the grid, and write what its picture
        //      shows and the pane still lacks. Paint the picture only if the
        //      pane's terminal cannot know it: the ring had lost its beginning.
        //   3. Let the held chunks go, and fit the pane to its box. The fit comes
        //      last, so nothing above is parsed at a size it was not written for.
        //   4. Ready: observers and timers start. If the program has ended, this is
        //      said now, behind its last line (`showEnd`).
        //
        // A pane is mounted when its terminal page is selected and when the
        // window is loaded, and each mount starts with an empty terminal. (Not
        // when a pane is maximized or the layout changes: the zone grid keeps
        // one cell per tab.)
        let history: Promise<ScrollbackRingWindow | null> | null = null;
        try {
          // The ring read resets the flow-control counters, and the chunks
          // counted after it are acked only if they reach this pane's
          // handler. On a cold mount the handler is registered, but its
          // runner-side listener may still be in flight: wait for it.
          if (!isReconnecting) {
            await awaitOutputListener("cold mount");
            if (disposed) return;
          }
          history = readHistory();
          const arrived = await Promise.race([
            history,
            new Promise<"late">((resolve) =>
              setTimeout(() => resolve("late"), HISTORY_PATIENCE_MS),
            ),
          ]);
          if (disposed) return;
          if (arrived === "late") {
            stream.goOnWithoutHistory();
            note({ history: "late" });
            if (!outputUnsub) {
              outputUnsub = registerTerminalOutputHandler(terminalId, handleOutputPayload);
              void awaitOutputListener("reconnect");
            }
          } else if (arrived) {
            await writeHistory(arrived);
            if (disposed) return;
            // For every ring, an empty one included: it seeds
            // `nextExpectedOffset` and `writtenThrough`, so a hole after this
            // ring reads as a gap, and the reconnect path's late-attach resync
            // replays from here.
            stream.applyMountRing(arrived.endOffset, arrived.startOffset);
          }
        } catch (e) {
          // Without its history the pane is painted, and live output goes on.
          console.warn(`[Terminal ${terminalId}] scrollback replay failed:`, e);
        }
        if (disposed) return;

        // Drop/trim the part of each buffered chunk the ring replay above
        // already wrote, and owe an ack for the WHOLE chunk. The runner counted
        // every one of these bytes as sent; writing them with no render
        // callback (as this drain used to) left them on its books after every
        // remount, until a burst wedged the emission gate. Flushed
        // synchronously, so they land right behind the ring replay and ahead
        // of any live chunk.
        bytesReceivedRef.current += stream.drainPending();
        flushCoalesced();
        // Everything written so far is the replay; once xterm has parsed it,
        // report the marks it ends in and go live.
        backend.write(new Uint8Array(0), () => shellMarks.endReplay());

        // The fit below needs a container with non-zero dimensions. On fast
        // initial mount the layout is already done; on slow mount (off-screen
        // tab, second pane in a not-yet-laid-out grid) we need to wait. Without
        // this guard, fitAddon computes ~10x5 from a 0x0 box and the subsequent
        // terminal_resize SIGWINCHes Claude into a 10x5 redraw — the Rust grid
        // is then destructively resized and stays at 10x5 forever.
        const hasLayout = () => {
          const cc = containerRef.current;
          return !!cc && cc.clientWidth > 0 && cc.clientHeight > 0;
        };
        const waitForLayout = async (): Promise<boolean> => {
          const c = containerRef.current;
          if (!c) return false;
          if (hasLayout()) return true;
          return new Promise<boolean>((resolve) => {
            const ro = new ResizeObserver(() => {
              if (disposed) {
                ro.disconnect();
                resolve(false);
                return;
              }
              if (hasLayout()) {
                ro.disconnect();
                resolve(true);
              }
            });
            ro.observe(c);
            // Safety timeout — stop waiting after 1s and report what the box
            // measures then. A pane mounted hidden (`display: none`) still has
            // none, and claiming otherwise resized its PTY to the backend's
            // default size; it re-fits when it is revealed.
            setTimeout(() => {
              ro.disconnect();
              resolve(hasLayout());
            }, 1000);
          });
        };

        // Wait one paint frame so backend.cols/rows are valid after open().
        await new Promise<void>((resolve) => requestAnimationFrame(() => resolve()));
        if (disposed) return;
        const laidOut = await waitForLayout();
        if (disposed) return;
        // A pane mounted hidden skips both halves: it has no box to fit, and
        // a grid paint over its (stream-stale) buffer would splice history
        // once the reveal resync replays the dropped window. See
        // `mountBootstrapPlan`.
        const plan = () =>
          mountBootstrapPlan({
            hasLayout: laidOut,
            visible: visibleRef.current,
            behind: paneService.behind,
          });
        const bootstrapPlan = plan();

        let gridPaint = NOT_PAINTED;
        try {
          // Layer 4 polish: on the reconnect path the live `terminal-output`
          // listener was deferred past the ring replay. Attach it NOW, before
          // asking for the grid, holding live chunks until the paint lands so
          // none races it. Registering before the snapshot is what makes its
          // `stream_offset` usable: a byte past it reaches this handler.
          //
          // On reconnect the snapshot also resets the flow-control counters,
          // and `lateAttach` issues it only once the runner-side listener is
          // live (Tauri's `listen()` resolves after registration), so every
          // byte counted from the reset on reaches this pane and is acked.
          // The mount ring read's reset could not: no listener existed yet,
          // so a frame tee'd into the ring before it but counted after it
          // went to nobody (see `PaneOutputStream.beginLateAttach`).
          //
          // A cold mount holds its live chunks for the paint too, and gives the
          // last bytes the snapshot shows a moment to arrive.
          if (bootstrapPlan.paint && !stream.isWithoutHistory) {
            let answer: GridAnswer | undefined;
            if (isReconnecting) {
              answer = await stream.lateAttach({
                register: () => {
                  outputUnsub = registerTerminalOutputHandler(terminalId, handleOutputPayload);
                },
                listening: () => awaitOutputListener("reconnect"),
                isCancelled: () => disposed,
                snapshot: () => fetchGrid(true),
              });
            } else {
              stream.holdForPaint();
              answer = await fetchGrid(false);
              await stream.receivedThrough(answer.data?.stream_offset);
            }
            gridPaint = await showGrid(
              answer,
              isReconnecting ? "reconnect-bootstrap" : "mount-bootstrap",
              plan,
            );
          }
        } catch (err) {
          console.warn(`[Terminal ${terminalId}] grid bootstrap failed:`, err);
        }
        if (disposed) return;

        // Registered here only if the bootstrap above threw first or skipped
        // its paint (a pane reconnected while hidden). The resync this then
        // requests resets the counters, so it too waits for the listener.
        if (isReconnecting && !outputUnsub) {
          stream.beginLateAttach();
          outputUnsub = registerTerminalOutputHandler(terminalId, handleOutputPayload);
          await awaitOutputListener("reconnect fallback");
          if (disposed) return;
        }
        settlePaint(gridPaint);
        filled = true;

        // The pane's own size comes last. What was written so far belongs to the
        // program's size, so it is parsed first. A size that differs tells the
        // program to redraw, and its output follows live.
        // Behind a resync that is under way, the last fit does it.
        if (bootstrapPlan.resize) {
          flushCoalesced();
          await allParsed(backend);
          if (disposed) return;
        }
        if (stream.resyncInFlight || painting) {
          fitRef.current.asked = true;
        } else if (bootstrapPlan.resize) {
          try {
            backend.fit();
            // Refuse to ship a tiny resize that would wipe the grid: Claude's TUI
            // requires a non-trivial viewport, and anything below this is almost
            // certainly a measurement error.
            if (backend.cols >= 20 && backend.rows >= 5) {
              const resized = sendSize(backend, fitTerminal);
              // It waits for the same thread as a history that is late.
              if (!stream.isWithoutHistory) await resized;
            } else {
              console.warn(
                `[Terminal ${terminalId}] skipping bootstrap resize: too small (${backend.cols}x${backend.rows})`,
              );
            }
          } catch (err) {
            console.warn(`[Terminal ${terminalId}] bootstrap resize failed:`, err);
          }
          if (disposed) return;
        }

        // Reconnect callback fires only on actual reconnects (not first
        // mount), preserving the prior semantic.
        if (isReconnecting) {
          onReconnectedRef.current?.();
        }

        ready = true;
        releaseFit();
        note({ ready: true });
        if (exitedRef.current) void showEnd();
        if (stream.isWithoutHistory) void history?.then(fillLate);

        // Backend is live: the visibility tier may now run its services (the
        // ResizeObserver + the ack-floor/title-poll timer). A pane that
        // mounted hidden starts neither, and resyncs from the ring when it is
        // first revealed.
        paneService.markReady();
        applyScrollbackCap();
        // Seed the WebGL LRU with this pane's real visibility — the backend
        // claims its slot as visible (it has no visibility concept), and the
        // `visible` effect below ran before the backend existed, so a pane
        // that mounted hidden would otherwise outrank a watched one.
        setWebglSlotVisible(terminalId, visibleRef.current);
      })().catch((err) => {
        // The init IIFE used to be fire-and-forget. Anything it threw —
        // `createTerminalBackend` rejecting on WASM/WebGL, a link-provider or
        // key-handler wiring failure — vanished into an unhandled rejection,
        // leaving a half-built pane and no log line. The UI Bridge
        // registration no longer rides inside this path (see
        // `./bridgeInputRegistration.ts`), but the pane is still degraded and
        // that must be visible.
        console.error(`[Terminal ${terminalId}] backend initialization failed:`, err);
        note({ displayError: describeThrown(err, "no reason given") });
      });

      // Cleanup
      return () => {
        disposed = true;
        window.removeEventListener(REMOTE_HISTORY_EVENT, onRemoteHistory);
        // Flush any microtask-staged coalesced write synchronously so trailing
        // bytes reach the (about-to-be-disposed) backend rather than being
        // dropped. Harmless if nothing is staged.
        if (flushScheduled) flushCoalesced();
        reportParsed();
        if (answersRef.current === answers) answersRef.current = null;
        // This mount no longer parses the pane's output. The next mount
        // re-derives the marks from its ring replay (replay mode, above).
        shellMarks.unmounted();
        if (shellMarksRef.current === shellMarks) shellMarksRef.current = null;
        // Stops the ack timer + observer and hands acking back to the page tap.
        paneService.dispose();
        if (paneServiceRef.current === paneService) paneServiceRef.current = null;
        if (fitTimerRef.current) clearTimeout(fitTimerRef.current);
        clearTimeout(resyncHold);
        if (wheelScrollOverride) {
          container.removeEventListener("wheel", wheelScrollOverride, { capture: true });
        }
        if (contextMenuCopyPaste) {
          container.removeEventListener("contextmenu", contextMenuCopyPaste);
        }
        for (const d of disposables) d.dispose();
        outputUnsub?.();
        exitUnsub();
        // Hand consumption over to the per-page tap: this pane's render-acks
        // strand on dispose (the final write's completion callback never
        // fires), and if the emission gate is paused right now the tab would
        // enter a permanent emission blackout — the tap only proxy-acks
        // bytes it RECEIVES, so it could never reopen the gate on its own.
        // Resetting is safe: the unrendered backlog is being discarded with
        // the xterm buffer anyway.
        // Nothing to fall back to, since the pane is going, but a reset that
        // did not happen can leave the tab's gate paused: `flowReset` says so.
        flowReset("unmount");
        try {
          backendRef.current?.dispose();
        } catch {
          // xterm.js WebGL renderer may throw during disposal when its internal
          // options are already cleaned up (known issue with onShowLinkUnderline).
        }
        backendRef.current = null;
      };
      // eslint-disable-next-line react-hooks/exhaustive-deps -- mount-once effect; the bridge is read through `uiBridgeRef`, refreshed by its own effect above
    }, [terminalId, backendType, fitTerminal, reloads]);

    /**
     * UI Bridge input registration — its OWN effect, deliberately not part of
     * the backend-init IIFE above.
     *
     * Iteration 12 gave the registration a retry ladder but left it buried in
     * that IIFE, i.e. on the terminal *creation* path. Three exits in that path
     * skip everything after them — the `if (disposed) return` right after
     * `await createTerminalBackend(...)`, a rejection from
     * `createTerminalBackend` itself, and any throw in the wiring in between —
     * and the IIFE had no `.catch`, so all three were silent. The ladder was
     * never *called*, so it could not warn either. Restored panes lose exactly
     * those races: on a page reload every pane builds its backend at once into
     * a layout that is still settling, which is why 0 of 3 rehydrated panes were
     * registered while fresh spawns looked fine.
     *
     * Running from a separate mount effect decouples the two: this fires on
     * EVERY mount, fresh or rehydrated, and polls `backendRef` for the input
     * element rather than being handed one by the init path. Cleanup is
     * instance-keyed (see `./bridgeInputRegistration.ts`) so a stale unmount
     * can't evict the element a live instance just registered.
     */
    useEffect(() => {
      const termId = terminalId; // capture for closures
      // Tell the mount-INDEPENDENT half of the surface that a real view exists
      // for this pane, so `TerminalBridgeProxies` yields the id instead of
      // serving a live, visible pane through a hidden 1×1 textarea
      // (manual-test-loop iter 24, item 1). The probe is deliberately "is the
      // input element live *yet*", not "is this component mounted": a pane
      // mounts ~200ms before its backend finishes building, and yielding during
      // that window would answer ELEMENT_NOT_FOUND — iteration 17's defect.
      const releaseMountedView = registerMountedTerminalView(
        termId,
        () => !!backendRef.current?.getInputElement(),
      );
      const detach = attachBridgeInputRegistration({
        elementId: `terminal-input-${termId}`,
        // Read CURRENT values every attempt: the registry is context state a
        // fast-mounting pane can beat, and the xterm helper textarea is
        // renderer-created (a Ghostty backend attaches `term.textarea` later
        // still). A null captured at mount was the original defect.
        getRegistry: () => uiBridgeRef.current?.registry,
        getInputElement: () => backendRef.current?.getInputElement(),
        buildDescriptor: () => ({
          type: "textarea",
          label: `Terminal input (${termId.slice(0, 8)})`,
          actions: ["focus", "blur"],
          customActions: {
            sendKeys: {
              /**
               * `destructive` — raw bytes into a LIVE PTY.
               *
               * Three-dimension test [policy: operating-rules
               * `what-makes-an-action-destructive`]:
               *  1. RECONSTRUCTABLE? No. There is no undo for a PTY write: the
               *     bytes are in the process's stdin and may already have been
               *     executed. An observer can always tell it happened.
               *  2. WHO OWNS THE STATE? Not this session. These panes host the
               *     operator's shells and LIVE agent sessions, so this writes
               *     into another party's in-flight work — the dimension the
               *     policy says "frequently dominates" reversibility.
               *  3. NOTICED? The pane is mounted, so the write itself is
               *     visible; its CONSEQUENCES (a command that ran) are
               *     discovered later.
               *
               * Deciding dimension: 2, compounded by 1. `write` would be wrong
               * — that class is for reversible mutation of state you own.
               */
              id: "sendKeys",
              effect: "destructive",
              description:
                "Send key sequences to the terminal. Accepts `keys` as a raw string " +
                '(written verbatim), an array of key names (["Enter"]), or the SDK\'s ' +
                'descriptor array ([{ key: "c", modifiers: { ctrl: true } }]). Fails ' +
                "with TERMINAL_EXITED when the pane's process is gone.",
              handler: guardedHandler(
                "sendKeys",
                SEND_KEYS_SCHEMA,
                async (args) => {
                  // `toPtySequence` covers all three `keys` grammars. Before
                  // @qontinui/ui-bridge@0.24.0 (ui-bridge#165) the SDK's built-in
                  // `sendKeys` shadowed this handler, so it had never run and only
                  // ever anticipated the raw-string form — the two ARRAY forms the
                  // built-in used to serve would have been coerced by
                  // `TextEncoder.encode` and typed into the pane as the literal
                  // text "Enter" / "[object Object]", reported as success. See the
                  // header of `./terminalKeySequence.ts`.
                  const { keys } = args as { keys?: unknown };
                  return throwIfWriteFailed(
                    await writePtyRef.current(toPtySequence(keys), "ui_bridge_action"),
                  );
                },
                { valuesCheckedBy: "handler" },
              ),
            },
            writeToTerminal: {
              /**
               * `destructive` — raw bytes into a LIVE PTY.
               *
               * Three-dimension test [policy: operating-rules
               * `what-makes-an-action-destructive`]:
               *  1. RECONSTRUCTABLE? No. There is no undo for a PTY write: the
               *     bytes are in the process's stdin and may already have been
               *     executed. An observer can always tell it happened.
               *  2. WHO OWNS THE STATE? Not this session. These panes host the
               *     operator's shells and LIVE agent sessions, so this writes
               *     into another party's in-flight work — the dimension the
               *     policy says "frequently dominates" reversibility.
               *  3. NOTICED? The pane is mounted, so the write itself is
               *     visible; its CONSEQUENCES (a command that ran) are
               *     discovered later.
               *
               * Deciding dimension: 2, compounded by 1. `write` would be wrong
               * — that class is for reversible mutation of state you own.
               */
              id: "writeToTerminal",
              effect: "destructive",
              description:
                "Write text directly to the PTY (no keyboard events). Fails with " +
                "WRITE_TEXT_INVALID when `text` is not a string, and with TERMINAL_EXITED " +
                "when the pane's process is gone.",
              handler: guardedHandler(
                "writeToTerminal",
                TEXT_PAYLOAD_SCHEMA,
                async (args) => {
                  // TYPE-checked, not truthiness-checked (iter 24, item 2). The
                  // old `if (!text)` was a `string` ASSERTION: a non-string `text`
                  // sailed past it into `TextEncoder.encode`, which coerces via
                  // `String()`, so `{text: 42}` typed `42` and `{text: {a:1}}`
                  // typed `[object Object]` into a live shell — HTTP 200 with a
                  // byte count, because the write really did reach the PTY. Same
                  // class as the `sendKeys` P0, and it rejected the perfectly
                  // valid falsy string `"0"` into the bargain.
                  const { text } = args as { text?: unknown };
                  const value = requireTextPayload(text, WRITE_TEXT_INVALID, "writeToTerminal");
                  return throwIfWriteFailed(await writePtyRef.current(value, "ui_bridge_action"));
                },
                { valuesCheckedBy: "handler" },
              ),
            },
            paste: {
              /**
               * `destructive` — raw bytes into a LIVE PTY.
               *
               * Three-dimension test [policy: operating-rules
               * `what-makes-an-action-destructive`]:
               *  1. RECONSTRUCTABLE? No. There is no undo for a PTY write: the
               *     bytes are in the process's stdin and may already have been
               *     executed. An observer can always tell it happened.
               *  2. WHO OWNS THE STATE? Not this session. These panes host the
               *     operator's shells and LIVE agent sessions, so this writes
               *     into another party's in-flight work — the dimension the
               *     policy says "frequently dominates" reversibility.
               *  3. NOTICED? The pane is mounted, so the write itself is
               *     visible; its CONSEQUENCES (a command that ran) are
               *     discovered later.
               *
               * Deciding dimension: 2, compounded by 1. `write` would be wrong
               * — that class is for reversible mutation of state you own.
               */
              id: "paste",
              effect: "destructive",
              description: "Read clipboard and write to PTY (same as Ctrl+V)",
              handler: async () => {
                // A REJECTED read throws CLIPBOARD_READ_FAILED; only a genuinely
                // empty clipboard is the zero-byte success below.
                const text = await readClipboardForPaste();
                if (!text) return { success: true, bytes: 0 };
                // Same bracketed-paste + newline normalization as the Ctrl+V
                // path (see `preparePaste.ts`).
                const prepared = preparePasteData(
                  text,
                  backendRef.current?.bracketedPasteMode ?? false,
                );
                return throwIfWriteFailed(await writePtyRef.current(prepared, "ui_bridge_action"));
              },
            },
            pasteText: {
              /**
               * `destructive` — raw bytes into a LIVE PTY.
               *
               * Three-dimension test [policy: operating-rules
               * `what-makes-an-action-destructive`]:
               *  1. RECONSTRUCTABLE? No. There is no undo for a PTY write: the
               *     bytes are in the process's stdin and may already have been
               *     executed. An observer can always tell it happened.
               *  2. WHO OWNS THE STATE? Not this session. These panes host the
               *     operator's shells and LIVE agent sessions, so this writes
               *     into another party's in-flight work — the dimension the
               *     policy says "frequently dominates" reversibility.
               *  3. NOTICED? The pane is mounted, so the write itself is
               *     visible; its CONSEQUENCES (a command that ran) are
               *     discovered later.
               *
               * Deciding dimension: 2, compounded by 1. `write` would be wrong
               * — that class is for reversible mutation of state you own.
               */
              id: "pasteText",
              effect: "destructive",
              description:
                "Paste literal text through the Ctrl+V path (bracketed-paste aware); no " +
                "clipboard/keyboard. Fails with PASTE_TEXT_INVALID when `text` is not a " +
                "string. For automated tests.",
              handler: guardedHandler(
                "pasteText",
                TEXT_PAYLOAD_SCHEMA,
                async (args) => {
                  // Same TYPE guard as `writeToTerminal` (iter 24, items 2 & 3).
                  // Before it, a non-string `text` reached `preparePasteData`'s
                  // `text.replace(...)` and came back as `Er.replace is not a
                  // function` — a minified internal identifier handed to an
                  // automation caller as the whole diagnosis.
                  const { text } = args as { text?: unknown };
                  const value = requireTextPayload(text, PASTE_TEXT_INVALID, "pasteText");
                  const b = backendRef.current;
                  const prepared = preparePasteData(value, b?.bracketedPasteMode ?? false);
                  // Same envelope as sendKeys / writeToTerminal: this is an
                  // automation surface, so a write that reached no process must
                  // not answer `success: true`.
                  return throwIfWriteFailed(
                    await writePtyRef.current(prepared, "ui_bridge_action"),
                  );
                },
                { valuesCheckedBy: "handler" },
              ),
            },
            getScrollback: {
              /**
               * `read` — observes the scrollback buffer and mutates nothing.
               *
               * Three-dimension test [policy: operating-rules
               * `what-makes-an-action-destructive`]: dimensions 1 and 3 do not
               * engage because no state changes, and the policy is explicit that
               * "reads are free and stay free". Deciding dimension: 1 — there is
               * nothing to reconstruct because nothing is lost.
               *
               * Scoped deliberately to the EFFECT axis. This is still a
               * disclosure surface (a terminal's contents), but `IREffect`
               * grades mutation and blast radius, not confidentiality, and
               * overloading it would make the one class an autonomous walk keys
               * on mean two different things.
               */
              id: "getScrollback",
              effect: "read",
              description:
                "Read the terminal scrollback buffer as plain text. Fails with " +
                "SCROLLBACK_MAX_LINES_INVALID when `maxLines` is not a positive integer.",
              handler: guardedHandler(
                "getScrollback",
                GET_SCROLLBACK_SCHEMA,
                (args) => {
                  // VALIDATED, not asserted (iter 25). `as { maxLines?: number }`
                  // was a cast over an HTTP body: a non-number made `startLine`
                  // NaN, `NaN < totalLines` false, and this loop returned ""
                  // — while the proxy path, whose `slice(NaN)` is `slice(0)`,
                  // returned the WHOLE buffer for the same request. An automation
                  // reading "" concludes the pane is idle. Whether a pane is
                  // mounted or proxy-backed is a property of the viewport, so the
                  // same script got both answers at different moments. See
                  // `./terminalScrollbackParams.ts`.
                  const { maxLines } = args as { maxLines?: unknown };
                  const limit = requireMaxLines(maxLines);
                  const b = backendRef.current;
                  if (!b) return "";
                  // COUNTS CONTENT LINES, not rendered rows (iter 26). The old
                  // `startLine = total - limit` walk spent the budget on
                  // `getBufferLength()`'s blank viewport padding and then threw
                  // the blanks away with `if (line)`, so a 3-line pane in a
                  // 34-row viewport answered `""` for every `maxLines` below 34 —
                  // including `maxLines: 1` — while the proxy path, counting real
                  // ring lines, answered the last line. Same request, HTTP 200 on
                  // both, and which one you got depended on where the flow grid
                  // had scrolled. `scrollbackTail` is the SINGLE implementation
                  // both paths now call.
                  return scrollbackTail(b.getBufferLength(), (i) => b.getBufferLine(i), limit);
                },
                { valuesCheckedBy: "handler" },
              ),
            },
          },
        }),
        onGiveUp: (elapsedMs, lastError) => {
          // Loud, not silent: a pane with no registered element is invisible
          // to every terminal custom action, and the whole point of this item
          // is that the failure left no trace.
          console.error(
            `[Terminal ${termId}] UI Bridge registration never landed after ${elapsedMs}ms — ` +
              `terminal-input-${termId} is NOT registered; custom actions on this pane will ` +
              `answer ELEMENT_NOT_FOUND`,
            lastError ?? "(no error thrown; the input element or the registry never appeared)",
          );
          // …and OBSERVABLE. Iteration 17 reported "the give-up warning never
          // fires"; a `console.error` inside WebView2 never reaches the runner
          // log, so it could not have been seen even if it had. Same reasoning
          // as `terminal_report_tree_reset`. Fire-and-forget.
          invoke("terminal_report_bridge_registration_failure", {
            terminalId: termId,
            elementId: `terminal-input-${termId}`,
            reason: "instance-ladder",
            elapsedMs: Math.round(elapsedMs),
            detail:
              lastError === undefined
                ? null
                : describeThrown(lastError, "bridge registration failed"),
          }).catch(() => {});
        },
      });
      return () => {
        // Order matters: drop the "a live view exists" record BEFORE releasing
        // the registration, so the proxy's very next tick sees an unowned id
        // with no live view and reclaims it. The other order leaves a window
        // where the proxy still yields to a view that is already gone.
        releaseMountedView();
        detach();
      };
    }, [terminalId]);

    // The runner says when this session's work is finished, or resumes.
    useEffect(
      () => watchTerminalFinished(terminalId, applyScrollbackCap),
      [terminalId, applyScrollbackCap],
    );

    /**
     * Drive the visibility tier (Phase 2 / A4). Hidden ⇒ the pane stops its
     * timers, its ResizeObserver and its xterm writes, and the page tap takes
     * over flow-control acks; visible ⇒ they restart, the pane re-fits +
     * focuses, and the ring replays whatever it missed.
     *
     * Deliberately keyed on `visible` alone, NOT on the flow-mode
     * classification: `classifyTabs` marks every tab of a preset layout
     * "assigned" (all mounted) and never consults viewport proximity, so a
     * flow-mode-only tier would leave preset layouts — maximized single view,
     * compact zone cards, the parked cells of unzoned / off-screen tabs — paying full
     * cost for panes nobody can see.
     *
     * The WebGL LRU is told too: a hidden pane is the first candidate to be
     * downgraded to Canvas when another pane needs a context, and a revealed
     * one is promoted to most-recently-used. No-op on backends that hold no
     * WebGL context (ghostty is Canvas 2D).
     */
    useEffect(() => {
      // Shown: writes resume here (the reveal resync first), so a drop clear
      // queued while hidden no longer sits behind everything written. Told
      // before the pane service starts them.
      if (visible) shellMarksRef.current?.resumed();
      paneServiceRef.current?.setVisible(visible);
      setWebglSlotVisible(terminalId, visible);
    }, [visible, terminalId]);

    // Hiding a finished pane is what lets its buffer be trimmed.
    useEffect(() => applyScrollbackCap(), [visible, applyScrollbackCap]);

    return (
      // Wrapper exists so the find bar can overlay as a React-managed
      // sibling: xterm imperatively appends its own DOM into the inner
      // container div, and mixing React children with foreign nodes in the
      // same parent invites reconciliation surprises.
      <div
        className={`relative h-full w-full ${visible ? "" : "hidden"}`}
        {...terminalViewAttrs(terminalId)}
      >
        <div ref={containerRef} className="h-full w-full" style={{ padding: "4px 0 0 4px" }} />
        {findOpen && (
          <TerminalFindBar
            key={findFocusSeq}
            query={findQuery}
            onQueryChange={handleFindQueryChange}
            resultIndex={findResults.resultIndex}
            resultCount={findResults.resultCount}
            caseSensitive={findOpts.caseSensitive}
            wholeWord={findOpts.wholeWord}
            regex={findOpts.regex}
            onToggleCase={() => toggleFindOpt("caseSensitive")}
            onToggleWholeWord={() => toggleFindOpt("wholeWord")}
            onToggleRegex={() => toggleFindOpt("regex")}
            onNext={() => runFind("next")}
            onPrev={() => runFind("prev")}
            onClose={closeFind}
          />
        )}
        <PaneNotice
          terminalId={terminalId}
          visible={visible}
          facts={facts}
          reloads={reloads}
          onReload={() => setReloads((n) => n + 1)}
          belowFindBar={findOpen}
        />
      </div>
    );
  },
);

export const TerminalInstance = memo(TerminalInstanceInner);
