export type Maybe<T> = T | null;
export type InputMaybe<T> = Maybe<T>;
export type Exact<T extends { [key: string]: unknown }> = { [K in keyof T]: T[K] };
export type MakeOptional<T, K extends keyof T> = Omit<T, K> & { [SubKey in K]?: Maybe<T[SubKey]> };
export type MakeMaybe<T, K extends keyof T> = Omit<T, K> & { [SubKey in K]: Maybe<T[SubKey]> };
export type MakeEmpty<T extends { [key: string]: unknown }, K extends keyof T> = {
  [_ in K]?: never;
};
export type Incremental<T> =
  | T
  | { [P in keyof T]?: P extends " $fragmentName" | "__typename" ? T[P] : never };
/** All built-in and custom scalars, mapped to their actual values */
export type Scalars = {
  ID: { input: string; output: string };
  String: { input: string; output: string };
  Boolean: { input: boolean; output: boolean };
  Int: { input: number; output: number };
  Float: { input: number; output: number };
  /** A scalar that can represent any JSON value. */
  JSON: { input: unknown; output: unknown };
};

/** Result of a UI Bridge action (click, navigate, etc.). */
export type ActionResult = {
  /** Response data from the browser (if successful). */
  data?: Maybe<Scalars["JSON"]["output"]>;
  /** Action execution time in milliseconds. */
  durationMs: Scalars["String"]["output"];
  /** Structured error detail (if failed). */
  error?: Maybe<UiBridgeErrorDetail>;
  /** Whether the action succeeded. */
  success: Scalars["Boolean"]["output"];
};

export type AiOutputChunkEvent = {
  accumulatedLength: Scalars["Int"]["output"];
  chunk: Scalars["String"]["output"];
  taskRunId: Scalars["String"]["output"];
};

/** Circuit breaker state for the UI Bridge relay. */
export const CircuitBreakerState = {
  /** Circuit is closed — requests flow normally. */
  Closed: "CLOSED",
  /** Circuit is half-open — a single probe request is allowed through. */
  HalfOpen: "HALF_OPEN",
  /** Circuit is open — requests are rejected to prevent cascading failure. */
  Open: "OPEN",
} as const;

export type CircuitBreakerState = (typeof CircuitBreakerState)[keyof typeof CircuitBreakerState];
/** Union of all cost-related events for the `costEvents` subscription. */
export type CostEvent = GqlBudgetWarningEvent | GqlCostAnomalyEvent | GqlCostUpdateEvent;

/** Input for creating a new task run. */
export type CreateTaskRunInput = {
  autoContinue?: Scalars["Boolean"]["input"];
  configId?: InputMaybe<Scalars["String"]["input"]>;
  maxSessions?: InputMaybe<Scalars["Int"]["input"]>;
  prompt?: InputMaybe<Scalars["String"]["input"]>;
  taskName: Scalars["String"]["input"];
  taskType?: Scalars["String"]["input"];
  workflowId?: InputMaybe<Scalars["String"]["input"]>;
  workflowName?: InputMaybe<Scalars["String"]["input"]>;
};

export type FindingDetectedEvent = {
  finding: Scalars["JSON"]["output"];
};

export type FindingResolvedEvent = {
  finding: Scalars["JSON"]["output"];
};

export type GenericRunnerEvent = {
  data: Scalars["JSON"]["output"];
  eventType: Scalars["String"]["output"];
};

/**
 * The wire discriminant of a bounded read's bound — GraphQL mirror of
 * `qontinui_types::page::BoundKind`.
 */
export const GqlBoundKind = {
  /** A probe fired; more rows exist, `total` is null. */
  AtLeast: "AT_LEAST",
  /** The page holds everything from its start position. */
  Complete: "COMPLETE",
  /** A count ran; `total` is a number. */
  Exact: "EXACT",
  /** Did not resolve; `truncated` and `total` are null. */
  Unknown: "UNKNOWN",
} as const;

export type GqlBoundKind = (typeof GqlBoundKind)[keyof typeof GqlBoundKind];
/**
 * The shared bounded-read envelope (plan
 * `2026-09-05-every-bounded-read-is-a-page-that-reads-as-a-corpus` §3
 * Layer 2) — GraphQL mirror of `qontinui_types::page::BoundedReadMeta`, key
 * for key. GraphQL cannot flatten, so a bounded query nests it as `page`.
 */
export type GqlBoundedReadMeta = {
  /** False only when the store is unprovisioned. */
  available: Scalars["Boolean"]["output"];
  /** Which kind of bound produced `total` / `truncated`. */
  boundKind: GqlBoundKind;
  /** Items in this page (the legacy spelling of `shown`). */
  count: Scalars["Int"]["output"];
  /** For a ranked read that cannot page: the door that walks the corpus. */
  enumerateVia?: Maybe<Scalars["String"]["output"]>;
  /** A filter narrowed before the read ran, or null. */
  filterNarrowed?: Maybe<GqlFilterNarrowing>;
  /** The cap actually applied to this page. */
  limit: Scalars["Int"]["output"];
  /** The opaque token for the next page — pass it back verbatim as `cursor`. */
  nextCursor?: Maybe<Scalars["String"]["output"]>;
  /** Items in this page. */
  shown: Scalars["Int"]["output"];
  /** The exact count from this page's start position, when one ran. */
  total?: Maybe<Scalars["Int"]["output"]>;
  /** Whether more exists beyond this page; null when unknown. */
  truncated?: Maybe<Scalars["Boolean"]["output"]>;
};

/** Budget warning when consumption exceeds a threshold. */
export type GqlBudgetWarningEvent = {
  budgetLimitUsd: Scalars["Float"]["output"];
  message: Scalars["String"]["output"];
  remainingFraction: Scalars["Float"]["output"];
  taskRunId: Scalars["String"]["output"];
  timestamp: Scalars["String"]["output"];
  totalCostUsd: Scalars["Float"]["output"];
};

/** Cost anomaly detected via statistical analysis. */
export type GqlCostAnomalyEvent = {
  costUsd: Scalars["Float"]["output"];
  meanCostUsd: Scalars["Float"]["output"];
  message: Scalars["String"]["output"];
  stdDev: Scalars["Float"]["output"];
  taskRunId: Scalars["String"]["output"];
  timestamp: Scalars["String"]["output"];
  zScore: Scalars["Float"]["output"];
};

/** Real-time cost update after each AI call. */
export type GqlCostUpdateEvent = {
  /** Cache creation tokens (u64 as string for GraphQL BigInt compat). */
  cacheCreationTokens: Scalars["String"]["output"];
  cacheHitRate: Scalars["Float"]["output"];
  /** Cache read tokens (u64 as string for GraphQL BigInt compat). */
  cacheReadTokens: Scalars["String"]["output"];
  costUsd: Scalars["Float"]["output"];
  cumulativeCostUsd: Scalars["Float"]["output"];
  /** Input tokens (u64 as string for GraphQL BigInt compat). */
  inputTokens: Scalars["String"]["output"];
  iteration?: Maybe<Scalars["Int"]["output"]>;
  /** Output tokens (u64 as string for GraphQL BigInt compat). */
  outputTokens: Scalars["String"]["output"];
  phase: Scalars["String"]["output"];
  taskRunId: Scalars["String"]["output"];
  timestamp: Scalars["String"]["output"];
};

/** An error event captured from application logs. */
export type GqlErrorEvent = {
  errorCode?: Maybe<Scalars["String"]["output"]>;
  errorType?: Maybe<Scalars["String"]["output"]>;
  filePath?: Maybe<Scalars["String"]["output"]>;
  firstSeenAt: Scalars["String"]["output"];
  id: Scalars["Int"]["output"];
  lastSeenAt: Scalars["String"]["output"];
  lineNumber?: Maybe<Scalars["Int"]["output"]>;
  logSourceName: Scalars["String"]["output"];
  message: Scalars["String"]["output"];
  occurrenceCount: Scalars["Int"]["output"];
  severity: Scalars["String"]["output"];
  signatureHash: Scalars["String"]["output"];
  stackTrace?: Maybe<Scalars["String"]["output"]>;
  status: Scalars["String"]["output"];
  taskRunId?: Maybe<Scalars["String"]["output"]>;
};

/** A detected pattern across multiple errors. */
export type GqlErrorPattern = {
  description?: Maybe<Scalars["String"]["output"]>;
  errorIds: Array<Scalars["Int"]["output"]>;
  frequency: Scalars["Int"]["output"];
  name: Scalars["String"]["output"];
  patternType: Scalars["String"]["output"];
};

/** Summary statistics for error events. */
export type GqlErrorSummary = {
  criticalCount: Scalars["Int"]["output"];
  errorCount: Scalars["Int"]["output"];
  totalCount: Scalars["Int"]["output"];
  unresolvedCount: Scalars["Int"]["output"];
  warningCount: Scalars["Int"]["output"];
};

/**
 * A filter the surface narrowed before the read ran — GraphQL mirror of
 * `qontinui_types::page::FilterNarrowing`.
 */
export type GqlFilterNarrowing = {
  /** How many of its values the read applied. */
  applied: Scalars["Int"]["output"];
  /** The cap that dropped the rest. */
  cap: Scalars["Int"]["output"];
  /** The query parameter that was narrowed. */
  parameter: Scalars["String"]["output"];
};

/** A finding detected by AI analysis. */
export type GqlFinding = {
  actionType: GqlFindingActionType;
  category: GqlFindingCategory;
  codeContext?: Maybe<GqlFindingCodeContext>;
  description: Scalars["String"]["output"];
  detectedAt: Scalars["String"]["output"];
  id: Scalars["String"]["output"];
  resolution?: Maybe<Scalars["String"]["output"]>;
  resolvedAt?: Maybe<Scalars["String"]["output"]>;
  resolvedInSession?: Maybe<Scalars["Int"]["output"]>;
  sessionNum: Scalars["Int"]["output"];
  severity: GqlFindingSeverity;
  signatureHash: Scalars["String"]["output"];
  status: GqlFindingStatus;
  taskRunId: Scalars["String"]["output"];
  title: Scalars["String"]["output"];
  updatedAt: Scalars["String"]["output"];
  userResponse?: Maybe<Scalars["String"]["output"]>;
};

/** Finding action type. */
export const GqlFindingActionType = {
  AutoFix: "AUTO_FIX",
  Informational: "INFORMATIONAL",
  Manual: "MANUAL",
  NeedsUserInput: "NEEDS_USER_INPUT",
} as const;

export type GqlFindingActionType = (typeof GqlFindingActionType)[keyof typeof GqlFindingActionType];
/** Finding category enum for GraphQL. */
export const GqlFindingCategory = {
  AlreadyFixed: "ALREADY_FIXED",
  CodeBug: "CODE_BUG",
  ConfigIssue: "CONFIG_ISSUE",
  DataMigration: "DATA_MIGRATION",
  Documentation: "DOCUMENTATION",
  Enhancement: "ENHANCEMENT",
  ExpectedBehavior: "EXPECTED_BEHAVIOR",
  Performance: "PERFORMANCE",
  RuntimeIssue: "RUNTIME_ISSUE",
  Security: "SECURITY",
  TestIssue: "TEST_ISSUE",
  Todo: "TODO",
  Warning: "WARNING",
} as const;

export type GqlFindingCategory = (typeof GqlFindingCategory)[keyof typeof GqlFindingCategory];
/** Code context for a finding. */
export type GqlFindingCodeContext = {
  column?: Maybe<Scalars["Int"]["output"]>;
  file?: Maybe<Scalars["String"]["output"]>;
  line?: Maybe<Scalars["Int"]["output"]>;
  snippet?: Maybe<Scalars["String"]["output"]>;
};

/** Finding severity enum for GraphQL. */
export const GqlFindingSeverity = {
  Critical: "CRITICAL",
  High: "HIGH",
  Info: "INFO",
  Low: "LOW",
  Medium: "MEDIUM",
} as const;

export type GqlFindingSeverity = (typeof GqlFindingSeverity)[keyof typeof GqlFindingSeverity];
/** Finding lifecycle status. */
export const GqlFindingStatus = {
  Deferred: "DEFERRED",
  Detected: "DETECTED",
  InProgress: "IN_PROGRESS",
  NeedsInput: "NEEDS_INPUT",
  Resolved: "RESOLVED",
  WontFix: "WONT_FIX",
} as const;

export type GqlFindingStatus = (typeof GqlFindingStatus)[keyof typeof GqlFindingStatus];
/** Summary statistics for findings in a task run. */
export type GqlFindingSummary = {
  byCategory: Scalars["JSON"]["output"];
  bySeverity: Scalars["JSON"]["output"];
  byStatus: Scalars["JSON"]["output"];
  needsInputCount: Scalars["Int"]["output"];
  outstandingCount: Scalars["Int"]["output"];
  resolvedCount: Scalars["Int"]["output"];
  taskRunId: Scalars["String"]["output"];
  total: Scalars["Int"]["output"];
};

/** Single loop instance status within a multi-loop. */
export type GqlLoopInstanceStatus = {
  currentIteration: Scalars["Int"]["output"];
  error?: Maybe<Scalars["String"]["output"]>;
  isPipeline: Scalars["Boolean"]["output"];
  label?: Maybe<Scalars["String"]["output"]>;
  loopId: Scalars["String"]["output"];
  /** `None` means the loop has no iteration cap (unlimited). */
  maxIterations?: Maybe<Scalars["Int"]["output"]>;
  phase: Scalars["String"]["output"];
  running: Scalars["Boolean"]["output"];
  startedAt?: Maybe<Scalars["String"]["output"]>;
  targetRunnerId?: Maybe<Scalars["String"]["output"]>;
  targetRunnerPort: Scalars["Int"]["output"];
  workflowId: Scalars["String"]["output"];
};

/** Multi-loop aggregated status. */
export type GqlMultiLoopStatus = {
  allComplete: Scalars["Boolean"]["output"];
  anyError: Scalars["Boolean"]["output"];
  loops: Array<GqlLoopInstanceStatus>;
  stopAllOnError: Scalars["Boolean"]["output"];
};

/** Orchestration loop status. */
export type GqlOrchestrationLoopStatus = {
  currentIteration: Scalars["Int"]["output"];
  error?: Maybe<Scalars["String"]["output"]>;
  phase: Scalars["String"]["output"];
  running: Scalars["Boolean"]["output"];
  startedAt?: Maybe<Scalars["String"]["output"]>;
};

/** Overall runner status. */
export type GqlRunnerStatus = {
  aiAnalysisRunning: Scalars["Boolean"]["output"];
  apiPort: Scalars["Int"]["output"];
  configLoaded: Scalars["Boolean"]["output"];
  configPath?: Maybe<Scalars["String"]["output"]>;
  executorRunning: Scalars["Boolean"]["output"];
  executorState: Scalars["String"]["output"];
  instanceName?: Maybe<Scalars["String"]["output"]>;
};

/** A task run — the single concept for all runs (AI, automation, or mixed). */
export type GqlTaskRun = {
  autoContinue: Scalars["Boolean"]["output"];
  blocksParent: Scalars["Boolean"]["output"];
  bridgeId?: Maybe<Scalars["String"]["output"]>;
  completedAt?: Maybe<Scalars["String"]["output"]>;
  configId?: Maybe<Scalars["String"]["output"]>;
  createdAt: Scalars["String"]["output"];
  depth: Scalars["Int"]["output"];
  errorMessage?: Maybe<Scalars["String"]["output"]>;
  fixerSourceTaskRunId?: Maybe<Scalars["String"]["output"]>;
  followUpSourceTaskRunId?: Maybe<Scalars["String"]["output"]>;
  goalAchieved?: Maybe<Scalars["Boolean"]["output"]>;
  id: Scalars["String"]["output"];
  isFixer: Scalars["Boolean"]["output"];
  isFollowUp: Scalars["Boolean"]["output"];
  isMetaOptimizer: Scalars["Boolean"]["output"];
  isReflection: Scalars["Boolean"]["output"];
  isReview: Scalars["Boolean"]["output"];
  maxSessions?: Maybe<Scalars["Int"]["output"]>;
  parentTaskRunId?: Maybe<Scalars["String"]["output"]>;
  prompt?: Maybe<Scalars["String"]["output"]>;
  reflectionSourceTaskRunId?: Maybe<Scalars["String"]["output"]>;
  remainingWork?: Maybe<Scalars["String"]["output"]>;
  resultData?: Maybe<Scalars["JSON"]["output"]>;
  rootTaskRunId?: Maybe<Scalars["String"]["output"]>;
  sessionsCount: Scalars["Int"]["output"];
  status: Scalars["String"]["output"];
  summary?: Maybe<Scalars["String"]["output"]>;
  taskName: Scalars["String"]["output"];
  taskType: Scalars["String"]["output"];
  triggeredBy?: Maybe<Scalars["String"]["output"]>;
  updatedAt: Scalars["String"]["output"];
  workflowId?: Maybe<Scalars["String"]["output"]>;
  workflowName?: Maybe<Scalars["String"]["output"]>;
  workflowType?: Maybe<Scalars["String"]["output"]>;
  workspaceId?: Maybe<Scalars["String"]["output"]>;
};

/**
 * One byte-cursor page of a task run's output (see
 * `graphql::output_page`).
 */
export type GqlTaskRunOutput = {
  /**
   * This page's text: at most `page.limit` bytes, never splitting a
   * character.
   */
  content: Scalars["String"]["output"];
  /**
   * The bounded-read envelope: pass `page.nextCursor` back as `cursor` for
   * the following page; `null` means this page reaches the end.
   */
  page: GqlBoundedReadMeta;
  /** The task run ID. */
  taskRunId: Scalars["String"]["output"];
  /** Length of the WHOLE output in bytes, whatever page this is. */
  totalLength: Scalars["Int"]["output"];
};

/** Full unified workflow definition including step details as JSON. */
export type GqlWorkflow = {
  agenticSteps: Scalars["JSON"]["output"];
  approvalGate: Scalars["Boolean"]["output"];
  category: Scalars["String"]["output"];
  completionSteps: Scalars["JSON"]["output"];
  createdAt: Scalars["String"]["output"];
  description: Scalars["String"]["output"];
  enforceTokenBudget: Scalars["Boolean"]["output"];
  id: Scalars["String"]["output"];
  isFavorite: Scalars["Boolean"]["output"];
  /** `None` is rendered as "unlimited" in clients; a positive value is the cap. */
  maxIterations?: Maybe<Scalars["Int"]["output"]>;
  model?: Maybe<Scalars["String"]["output"]>;
  multiAgentMode: Scalars["Boolean"]["output"];
  name: Scalars["String"]["output"];
  provider?: Maybe<Scalars["String"]["output"]>;
  reflectionMode: Scalars["Boolean"]["output"];
  setupSteps: Scalars["JSON"]["output"];
  stages: Scalars["JSON"]["output"];
  stopOnFailure: Scalars["Boolean"]["output"];
  strictCwd: Scalars["Boolean"]["output"];
  tags: Array<Scalars["String"]["output"]>;
  timeoutSeconds?: Maybe<Scalars["Int"]["output"]>;
  updatedAt: Scalars["String"]["output"];
  useWorktree: Scalars["Boolean"]["output"];
  verificationSteps: Scalars["JSON"]["output"];
  workflowArchitecture?: Maybe<Scalars["String"]["output"]>;
};

/** Summary of a unified workflow (lightweight, no step details). */
export type GqlWorkflowSummary = {
  category: Scalars["String"]["output"];
  createdAt: Scalars["String"]["output"];
  description: Scalars["String"]["output"];
  id: Scalars["String"]["output"];
  isFavorite: Scalars["Boolean"]["output"];
  /** `None` is rendered as "unlimited" in clients; a positive value is the cap. */
  maxIterations?: Maybe<Scalars["Int"]["output"]>;
  model?: Maybe<Scalars["String"]["output"]>;
  multiAgentMode: Scalars["Boolean"]["output"];
  name: Scalars["String"]["output"];
  provider?: Maybe<Scalars["String"]["output"]>;
  stageCount: Scalars["Int"]["output"];
  tags: Array<Scalars["String"]["output"]>;
  timeoutSeconds?: Maybe<Scalars["Int"]["output"]>;
  updatedAt: Scalars["String"]["output"];
  workflowArchitecture?: Maybe<Scalars["String"]["output"]>;
};

export type MutationRoot = {
  /** Create a new task run. */
  createTaskRun: GqlTaskRun;
  /** Delete a task run by ID. */
  deleteTaskRun: Scalars["Boolean"]["output"];
  /** Delete a unified workflow by ID. */
  deleteWorkflow: Scalars["Boolean"]["output"];
  /** Pause a running task run. */
  pauseTaskRun: Scalars["Boolean"]["output"];
  /** Simple ping mutation for connectivity testing. */
  ping: Scalars["String"]["output"];
  /** Set a user response on a finding that needs input. */
  respondToFinding: Scalars["Boolean"]["output"];
  /**
   * Run a unified workflow by ID. Creates a task run record and returns it.
   * Note: For full workflow execution (verification-agentic loop), use
   * POST /unified-workflows/{id}/run which handles session management,
   * command sanitization, and the full executor pipeline.
   */
  runWorkflow: GqlTaskRun;
  /** Stop a running task run (kills AI processes and marks as stopped). */
  stopTaskRun: Scalars["Boolean"]["output"];
  /** Clear captured console errors. */
  uiBridgeClearConsoleErrors: ActionResult;
  /** Evaluate a JavaScript expression in the browser. */
  uiBridgeEvaluate: Scalars["JSON"]["output"];
  /** Execute an action on a UI element (click, type, scroll, etc.). */
  uiBridgeExecuteAction: ActionResult;
  /** Fill a form with the provided values. */
  uiBridgeFillForm: ActionResult;
  /** Navigate back in browser history. */
  uiBridgePageBack: ActionResult;
  /** Navigate forward in browser history. */
  uiBridgePageForward: ActionResult;
  /** Navigate to a URL. Unrouted targets are rejected, not reported as success. */
  uiBridgePageNavigate: ActionResult;
  /** Refresh the current page. */
  uiBridgePageRefresh: ActionResult;
  /** Execute a CSS selector query in the browser. */
  uiBridgeQuerySelector: Scalars["JSON"]["output"];
  /** Execute any UI Bridge command with raw JSON params. */
  uiBridgeRawCommand: ActionResult;
  /** Trigger redo in the connected browser. */
  uiBridgeRedo: ActionResult;
  /** Reset the UI Bridge circuit breaker to Closed state. */
  uiBridgeResetCircuitBreaker: Scalars["Boolean"]["output"];
  /** Trigger undo in the connected browser. */
  uiBridgeUndo: ActionResult;
  /** Unpause a paused task run. */
  unpauseTaskRun: Scalars["Boolean"]["output"];
  /** Update a finding's status (e.g., resolve, defer, mark won't-fix). */
  updateFindingStatus: Scalars["Boolean"]["output"];
};

export type MutationRootCreateTaskRunArgs = {
  input: CreateTaskRunInput;
};

export type MutationRootDeleteTaskRunArgs = {
  id: Scalars["String"]["input"];
};

export type MutationRootDeleteWorkflowArgs = {
  id: Scalars["String"]["input"];
};

export type MutationRootPauseTaskRunArgs = {
  id: Scalars["String"]["input"];
};

export type MutationRootRespondToFindingArgs = {
  findingId: Scalars["String"]["input"];
  response: Scalars["String"]["input"];
};

export type MutationRootRunWorkflowArgs = {
  prompt?: InputMaybe<Scalars["String"]["input"]>;
  workflowId: Scalars["String"]["input"];
};

export type MutationRootStopTaskRunArgs = {
  id: Scalars["String"]["input"];
};

export type MutationRootUiBridgeEvaluateArgs = {
  expression: Scalars["String"]["input"];
};

export type MutationRootUiBridgeExecuteActionArgs = {
  action: Scalars["String"]["input"];
  elementId: Scalars["String"]["input"];
  params?: InputMaybe<Scalars["JSON"]["input"]>;
};

export type MutationRootUiBridgeFillFormArgs = {
  formId?: InputMaybe<Scalars["String"]["input"]>;
  values: Scalars["JSON"]["input"];
};

export type MutationRootUiBridgePageNavigateArgs = {
  url: Scalars["String"]["input"];
};

export type MutationRootUiBridgePageRefreshArgs = {
  hard?: Scalars["Boolean"]["input"];
};

export type MutationRootUiBridgeQuerySelectorArgs = {
  selector: Scalars["String"]["input"];
};

export type MutationRootUiBridgeRawCommandArgs = {
  command: Scalars["String"]["input"];
  params?: InputMaybe<Scalars["JSON"]["input"]>;
};

export type MutationRootUnpauseTaskRunArgs = {
  id: Scalars["String"]["input"];
};

export type MutationRootUpdateFindingStatusArgs = {
  input: UpdateFindingStatusInput;
};

export type OrchestratorStateChangeEvent = {
  iteration?: Maybe<Scalars["Int"]["output"]>;
  phase: Scalars["String"]["output"];
  stateData?: Maybe<Scalars["JSON"]["output"]>;
  taskRunId: Scalars["String"]["output"];
  workflowStage: Scalars["String"]["output"];
};

export type QueryRoot = {
  /** Get child task runs of a parent task. */
  childTaskRuns: Array<GqlTaskRun>;
  /** Get error events from the error monitor with optional filters. */
  errorEvents: Array<GqlErrorEvent>;
  /**
   * Get detected error patterns, optionally scoped to a task run.
   * Delegates to the curator's pattern detection via SQLite (build_context).
   */
  errorPatterns: Array<GqlErrorPattern>;
  /** Get error summary statistics, optionally scoped to a task run. */
  errorSummary: GqlErrorSummary;
  /** Get finding summary statistics for a task run. */
  findingSummary: GqlFindingSummary;
  /** Get findings for a specific task run. */
  findings: Array<GqlFinding>;
  /** Get aggregated status of all orchestration loops. */
  multiOrchestrationLoopStatus: GqlMultiLoopStatus;
  /** Get orchestration loop status. */
  orchestrationLoopStatus: GqlOrchestrationLoopStatus;
  /** Get the current runner status. */
  runnerStatus: GqlRunnerStatus;
  /** List only currently running task runs. */
  runningTaskRuns: Array<GqlTaskRun>;
  /** List all connected SDK app connections. */
  sdkConnections: Array<SdkConnectionInfo>;
  /** Get a single task run by ID. */
  taskRun?: Maybe<GqlTaskRun>;
  /**
   * One page of a task run's output, walked from the start by an opaque
   * byte cursor: omit `cursor` for the first page and pass the previous
   * response's `page.nextCursor` for the next. `limit` is in bytes,
   * clamped to `1..=1048576`; a page never splits a character. A cursor
   * that this read did not mint for this run is refused with extension
   * `code: "cursor_malformed"`, `parameter: "cursor"`.
   */
  taskRunOutput: GqlTaskRunOutput;
  /** List recent task runs with optional filters. */
  taskRuns: Array<GqlTaskRun>;
  /** Get a specific component by ID. */
  uiBridgeComponent: Scalars["JSON"]["output"];
  /** Get all registered React/Vue/etc. components. */
  uiBridgeComponents: Scalars["JSON"]["output"];
  /** Get console errors from the connected browser. */
  uiBridgeConsoleErrors: Scalars["JSON"]["output"];
  /** Get full UI Bridge diagnostics as raw JSON. */
  uiBridgeDiagnostics: Scalars["JSON"]["output"];
  /** Get a specific element by ID. */
  uiBridgeElement: Scalars["JSON"]["output"];
  /** Get all registered UI elements from the connected browser. */
  uiBridgeElements: Scalars["JSON"]["output"];
  /** Get all forms on the current page. */
  uiBridgeForms: Scalars["JSON"]["output"];
  /** Get the current health status of the UI Bridge relay. */
  uiBridgeHealth: UiBridgeHealth;
  /** Get the idle/busy status of the browser. */
  uiBridgeIdleStatus: Scalars["JSON"]["output"];
  /** Get keyboard shortcuts registered in the connected app. */
  uiBridgeKeyboardShortcuts: Scalars["JSON"]["output"];
  /** Get network requests captured by the browser. */
  uiBridgeNetworkRequests: Scalars["JSON"]["output"];
  /**
   * Generic UI Bridge query — send any command and get raw JSON back.
   * Use this for commands not yet covered by typed resolvers.
   */
  uiBridgeRawQuery: Scalars["JSON"]["output"];
  /** Get the render log (in-memory circular buffer of render operations). */
  uiBridgeRenderLog: Scalars["JSON"]["output"];
  /** Get a full DOM snapshot from the connected browser. */
  uiBridgeSnapshot: Scalars["JSON"]["output"];
  /** Get a specific page spec by ID. */
  uiBridgeSpec: Scalars["JSON"]["output"];
  /** Get page specs registered via the UI Bridge SDK. */
  uiBridgeSpecs: Scalars["JSON"]["output"];
  /** Get undo/redo state from the connected browser. */
  uiBridgeUndoState: Scalars["JSON"]["output"];
  /** List all open windows/tabs. */
  uiBridgeWindows: Scalars["JSON"]["output"];
  /** Get a full workflow definition by ID. */
  workflow?: Maybe<GqlWorkflow>;
  /** List all unified workflows (summary view). */
  workflows: Array<GqlWorkflowSummary>;
};

export type QueryRootChildTaskRunsArgs = {
  parentTaskRunId: Scalars["String"]["input"];
};

export type QueryRootErrorEventsArgs = {
  limit?: Scalars["Int"]["input"];
  severity?: InputMaybe<Scalars["String"]["input"]>;
  status?: InputMaybe<Scalars["String"]["input"]>;
  taskRunId?: InputMaybe<Scalars["String"]["input"]>;
};

export type QueryRootErrorPatternsArgs = {
  taskRunId?: InputMaybe<Scalars["String"]["input"]>;
};

export type QueryRootErrorSummaryArgs = {
  taskRunId?: InputMaybe<Scalars["String"]["input"]>;
};

export type QueryRootFindingSummaryArgs = {
  taskRunId: Scalars["String"]["input"];
};

export type QueryRootFindingsArgs = {
  taskRunId: Scalars["String"]["input"];
};

export type QueryRootTaskRunArgs = {
  id: Scalars["String"]["input"];
};

export type QueryRootTaskRunOutputArgs = {
  cursor?: InputMaybe<Scalars["String"]["input"]>;
  id: Scalars["String"]["input"];
  limit?: Scalars["Int"]["input"];
};

export type QueryRootTaskRunsArgs = {
  limit?: Scalars["Int"]["input"];
  workflowType?: InputMaybe<Scalars["String"]["input"]>;
};

export type QueryRootUiBridgeComponentArgs = {
  id: Scalars["String"]["input"];
};

export type QueryRootUiBridgeElementArgs = {
  id: Scalars["String"]["input"];
};

export type QueryRootUiBridgeRawQueryArgs = {
  command: Scalars["String"]["input"];
  params?: InputMaybe<Scalars["JSON"]["input"]>;
};

export type QueryRootUiBridgeRenderLogArgs = {
  limit?: InputMaybe<Scalars["Int"]["input"]>;
};

export type QueryRootUiBridgeSpecArgs = {
  id: Scalars["String"]["input"];
};

export type QueryRootWorkflowArgs = {
  id: Scalars["String"]["input"];
};

/**
 * Typed runner event for the `runnerEvents` subscription.
 * Replaces untyped serde_json::Value events from /ws/events.
 */
export type RunnerEvent =
  | AiOutputChunkEvent
  | FindingDetectedEvent
  | FindingResolvedEvent
  | GenericRunnerEvent
  | GqlBudgetWarningEvent
  | GqlCostAnomalyEvent
  | GqlCostUpdateEvent
  | OrchestratorStateChangeEvent
  | StepProgressEvent
  | TaskRunUpdateEvent;

/** Information about an external SDK app connection. */
export type SdkConnectionInfo = {
  /** App identifier. */
  appId: Scalars["String"]["output"];
  /** Display name. */
  appName: Scalars["String"]["output"];
  /** Whether this is the active (selected) connection. */
  isActive: Scalars["Boolean"]["output"];
  /** Whether the app is currently responsive. */
  responsive: Scalars["Boolean"]["output"];
  /** Base URL of the connected app. */
  url: Scalars["String"]["output"];
};

export type StepProgressEvent = {
  details?: Maybe<Scalars["JSON"]["output"]>;
  status: Scalars["String"]["output"];
  stepIndex: Scalars["Int"]["output"];
  stepName: Scalars["String"]["output"];
  taskRunId: Scalars["String"]["output"];
  timestamp: Scalars["String"]["output"];
};

export type SubscriptionRoot = {
  /**
   * Cost event stream — pushes cost updates, budget warnings, and anomalies.
   * Optional filter to receive only events for a specific task run.
   */
  costEvents: CostEvent;
  /**
   * Finding updates stream — polls DB for finding changes on a task run.
   * Emits the full findings list whenever the count or statuses change.
   * Auto-closes when the task reaches a terminal status or after 30 minutes.
   */
  findingUpdates: Array<GqlFinding>;
  /**
   * Multi-loop status stream — pushes aggregated status of all loops at a configurable interval.
   * Auto-closes after all loops complete/stop/error or after 2 hours.
   */
  multiOrchestrationLoopStatusStream: GqlMultiLoopStatus;
  /**
   * Orchestration loop status stream — pushes loop state at a configurable interval.
   * Auto-closes after the loop reaches a terminal phase (Complete/Stopped/Error)
   * or after 2 hours.
   */
  orchestrationLoopStatusStream: GqlOrchestrationLoopStatus;
  /**
   * Typed runner event stream — replaces untyped /ws/events endpoint.
   * Optional filter to receive only specific event types.
   */
  runnerEvents: RunnerEvent;
  /**
   * Task run progress stream — replaces 3s polling for task run status.
   * Filters events to only those matching the specified task run ID.
   */
  taskRunProgress: RunnerEvent;
  /**
   * Health status stream — pushes UI Bridge health at a configurable interval.
   * Replaces polling GET /health with server push.
   */
  uiBridgeHealthStream: UiBridgeHealth;
};

export type SubscriptionRootCostEventsArgs = {
  taskRunId?: InputMaybe<Scalars["String"]["input"]>;
};

export type SubscriptionRootFindingUpdatesArgs = {
  intervalMs?: Scalars["Int"]["input"];
  taskRunId: Scalars["String"]["input"];
};

export type SubscriptionRootMultiOrchestrationLoopStatusStreamArgs = {
  intervalMs?: Scalars["Int"]["input"];
};

export type SubscriptionRootOrchestrationLoopStatusStreamArgs = {
  intervalMs?: Scalars["Int"]["input"];
};

export type SubscriptionRootRunnerEventsArgs = {
  filter?: InputMaybe<Array<Scalars["String"]["input"]>>;
};

export type SubscriptionRootTaskRunProgressArgs = {
  taskRunId: Scalars["String"]["input"];
};

export type SubscriptionRootUiBridgeHealthStreamArgs = {
  intervalMs?: Scalars["Int"]["input"];
};

export type TaskRunUpdateEvent = {
  details?: Maybe<Scalars["JSON"]["output"]>;
  iteration?: Maybe<Scalars["Int"]["output"]>;
  status: Scalars["String"]["output"];
  taskRunId: Scalars["String"]["output"];
  timestamp: Scalars["String"]["output"];
};

/**
 * Machine-readable error codes for UI Bridge operations.
 * Enables AI agents to match on error type rather than parsing strings.
 *
 * This is the ONLY declaration of the vocabulary. The GraphQL surface
 * (`graphql::types::UiBridgeErrorCode`, published in `graphql/schema.graphql`)
 * is a re-export of this very type via the `async_graphql::Enum` derive, so a
 * variant added here reaches GraphQL clients with no second list to update.
 * The GraphQL value names and the serde wire names are both
 * SCREAMING_SNAKE_CASE; `ui_bridge_error_code_graphql_names_equal_serde_wire_names`
 * (`graphql/schema.rs`) pins that.
 */
export const UiBridgeErrorCode = {
  ActionFailed: "ACTION_FAILED",
  /**
   * The requested action name is not in the element's advertised
   * `actions` list. Issued pre-IPC by `ui_bridge_execute_action_handler`
   * so the caller gets a flat HTTP 400 with the supported-action list in
   * `context.supported_actions` BEFORE the Phase 5 RecoveryExecutor can
   * synthesize a misleading `recovered:true` success against a side-action.
   * Loop iter-2 item 2 — mirrors the post-recovery contract-violation
   * branch's `data.code = "ACTION_NOT_SUPPORTED"` shape so callers see a
   * consistent envelope on both pre-IPC and post-recovery rejection.
   */
  ActionNotSupported: "ACTION_NOT_SUPPORTED",
  /**
   * The frontend refused the action before running it — ui-bridge's
   * canonical `UB-ACTION-REJECTED`, today a root-width mutation asked for
   * while another runs synchronously. The request was well formed and the
   * page is in a conflicting state, hence 409.
   */
  ActionRejected: "ACTION_REJECTED",
  /**
   * The frontend gave up waiting for a condition before it could act —
   * ui-bridge's canonical `UB-ACTION-TIMEOUT`, today the root-width lock a
   * responsive capture or a viewport constraint waits on (`budgetMs`) while
   * another capture holds it. Nothing was changed; the wait is retryable,
   * which is why the inner-failure status is 503, not 400.
   */
  ActionTimeout: "ACTION_TIMEOUT",
  AssertionFailed: "ASSERTION_FAILED",
  CircuitBreakerOpen: "CIRCUIT_BREAKER_OPEN",
  ConcurrencyLimitReached: "CONCURRENCY_LIMIT_REACHED",
  ElementNotEnabled: "ELEMENT_NOT_ENABLED",
  ElementNotFound: "ELEMENT_NOT_FOUND",
  ElementNotVisible: "ELEMENT_NOT_VISIBLE",
  ElementStale: "ELEMENT_STALE",
  /**
   * The **native** event loop has stopped pumping messages, so anything
   * that must be *dispatched* to it — `window.close()`, `AppHandle::exit`,
   * every window getter, `eval` from off-thread — silently queues instead
   * of running.
   *
   * Deliberately distinct from [`Self::FrontendNotReady`] and
   * [`Self::FrontendUnresponsive`], and the distinction is the whole point
   * of the variant: in this failure the frontend is typically **fine**
   * (WebView2 services `fetch` out-of-process, so the UI Bridge pong keeps
   * arriving) and it is the Win32 host loop that is wedged. A caller that
   * cannot tell the two apart retries a readiness wait that will never
   * succeed. Produced by the close door in `page.rs` off
   * `health_monitor::ui_thread_pumping`; see plan
   * `2026-08-19-runner-blocked-ui-thread-cannot-be-closed`, Phase 3.
   */
  EventLoopUnresponsive: "EVENT_LOOP_UNRESPONSIVE",
  FrontendNotReady: "FRONTEND_NOT_READY",
  FrontendUnresponsive: "FRONTEND_UNRESPONSIVE",
  InternalError: "INTERNAL_ERROR",
  /**
   * A request field is present but has the wrong shape / wrong name.
   * Issued specifically for per-action param-name validation (loop B
   * iter 2 — runner-side analogue of ui-bridge PR #33's SDK-boundary
   * `WRONG_TYPE_PARAM` gate). Carries a `didYouMean` recovery hint in
   * `context` so callers can self-correct without a round-trip.
   */
  InvalidParam: "INVALID_PARAM",
  InvalidRequest: "INVALID_REQUEST",
  /**
   * The `state` parameter on a `wait-for-element-state` request is not
   * one of the recognised enum values. The list is not repeated here —
   * `intents::ALLOWED_STATES` is the single source of truth, and a prose
   * copy is exactly how this drifted past the ui-bridge #144
   * `disabled`/`ariaDisabled` split.
   * Issued as a flat HTTP 400 with `context.allowed_states: [...]` so
   * callers can self-correct without parsing prose. Loop iter-2 item 3 —
   * mirrors the `tab/activate` -> `knownTabs` and the action-name gate's
   * envelope shape.
   *
   * Also what a request answers when a step it depends on has not run:
   * ui-bridge's `NO_BASELINE` (`design/evaluate/diff` before
   * `design/evaluate/baseline`) reads back as this code, at 400 with
   * `fix_request`, since the caller fixes it by running the missing step.
   */
  InvalidState: "INVALID_STATE",
  /**
   * The `tabId` on a `tab/activate` request is not in the static
   * `VALID_TAB_IDS` registry. Issued as a flat HTTP 400 with
   * `context.knownTabs: [...]` so callers can self-correct without
   * parsing prose. Loop iter-3 item 1 — previously the rejection
   * envelope had `error_detail = None`, so `error_detail.code` came
   * back as `null` even though the `error` prose and `data.knownTabs`
   * payload were present. Now the machine-readable code lives in
   * `error_detail.code = "INVALID_TAB_ID"` to match the rest of the
   * envelope taxonomy.
   */
  InvalidTabId: "INVALID_TAB_ID",
  /**
   * A required request field is missing. Sibling of [`InvalidParam`]
   * for the "field absent" case. The runner emits this for
   * `{action:"type", params:{}}` (no `text`, no `value`) so callers
   * get a deterministic 400 instead of a recovered no-op via the
   * LLM fallback.
   */
  MissingParam: "MISSING_PARAM",
  /**
   * The element is registered but has no DOM node to read — ui-bridge's
   * shared design runtime (`DesignRequestError`, code `NO_DOM_REFERENCE`)
   * refuses to answer design data for it rather than reading nothing. The
   * registry is out of step with the page, so the remedy is to resnapshot.
   */
  NoDomReference: "NO_DOM_REFERENCE",
  /** `pasteText`'s `text` was not a string. */
  PasteTextInvalid: "PASTE_TEXT_INVALID",
  /** `getScrollback`'s `maxLines` was not a positive integer. */
  ScrollbackMaxLinesInvalid: "SCROLLBACK_MAX_LINES_INVALID",
  /**
   * `sendKeys`' `keys` payload was not translatable to a PTY sequence.
   * Caller-payload error: the identical request will fail identically, so
   * the next action is `fix_request`.
   */
  SendKeysInvalid: "SEND_KEYS_INVALID",
  /**
   * A view-only action (`focus` / `blur`) was asked of a pane with no
   * mounted terminal view. NOT a payload error — the request is well
   * formed and the remedy is to bring the pane on screen, which is why it
   * carries `scroll_into_view` rather than `fix_request`.
   */
  TerminalNoMountedView: "TERMINAL_NO_MOUNTED_VIEW",
  Timeout: "TIMEOUT",
  UnknownAssertionType: "UNKNOWN_ASSERTION_TYPE",
  /**
   * A fetch the frontend makes on the caller's behalf failed upstream —
   * today the runtime spec loader's `GET /apps/{app}/spec/list`. The
   * caller's request was fine and the runner is fine; a DEPENDENCY
   * answered badly, which is a 502, never a 400. See
   * `request.rs::status_for_inner_failure`.
   */
  UpstreamFetchFailed: "UPSTREAM_FETCH_FAILED",
  WindowNotFound: "WINDOW_NOT_FOUND",
  /** `writeToTerminal`'s `text` was not a string. */
  WriteTextInvalid: "WRITE_TEXT_INVALID",
} as const;

export type UiBridgeErrorCode = (typeof UiBridgeErrorCode)[keyof typeof UiBridgeErrorCode];
/** Structured error detail with its typed next action. */
export type UiBridgeErrorDetail = {
  /** Machine-readable error code. */
  code: UiBridgeErrorCode;
  /** Additional context as JSON. */
  context?: Maybe<Scalars["JSON"]["output"]>;
  /** Human-readable error message. */
  message: Scalars["String"]["output"];
  /**
   * What the caller does next: the shared refusal vocabulary's
   * `NextActionKind` in its snake_case wire spelling (`"resnapshot"`,
   * `"retry_later"`, `"fix_request"`, `"none_terminal"`, …) — the same
   * value an HTTP caller reads at `error_detail.recovery.kind`.
   */
  recovery?: Maybe<Scalars["String"]["output"]>;
  /**
   * For `recovery: "retry_later"`: the earliest useful retry, in whole
   * seconds (rounded up, so never 0 for a sub-second delay). Absent when no
   * delay is known.
   */
  recoveryRetryAfterS?: Maybe<Scalars["Int"]["output"]>;
};

/** Real-time health status of the UI Bridge relay. */
export type UiBridgeHealth = {
  /** Current circuit breaker state. */
  circuitBreaker: CircuitBreakerState;
  /** Milliseconds since the last heartbeat. */
  heartbeatAgeMs: Scalars["String"]["output"];
  /** Timestamp of the last frontend heartbeat (epoch ms). */
  lastHeartbeat: Scalars["String"]["output"];
  /** Number of pending UI Bridge requests awaiting browser response. */
  pendingRequests: Scalars["Int"]["output"];
  /** Whether the browser frontend is responsive (last pong < 15s). */
  responsive: Scalars["Boolean"]["output"];
  /** Number of available semaphore permits (out of 6 max). */
  semaphoreAvailable: Scalars["Int"]["output"];
  /** Server uptime in seconds. */
  uptimeSeconds: Scalars["String"]["output"];
};

/** Input for updating a finding's status. */
export type UpdateFindingStatusInput = {
  findingId: Scalars["String"]["input"];
  resolution?: InputMaybe<Scalars["String"]["input"]>;
  status: GqlFindingStatus;
};

export type TaskRunFieldsFragment = {
  id: string;
  taskName: string;
  prompt?: string | null;
  taskType: string;
  status: string;
  sessionsCount: number;
  maxSessions?: number | null;
  autoContinue: boolean;
  errorMessage?: string | null;
  configId?: string | null;
  workflowName?: string | null;
  workflowId?: string | null;
  summary?: string | null;
  goalAchieved?: boolean | null;
  remainingWork?: string | null;
  workflowType?: string | null;
  parentTaskRunId?: string | null;
  rootTaskRunId?: string | null;
  depth: number;
  isReflection: boolean;
  isFollowUp: boolean;
  isFixer: boolean;
  isMetaOptimizer: boolean;
  createdAt: string;
  updatedAt: string;
  completedAt?: string | null;
};

export type FindingFieldsFragment = {
  id: string;
  taskRunId: string;
  sessionNum: number;
  category: GqlFindingCategory;
  severity: GqlFindingSeverity;
  status: GqlFindingStatus;
  actionType: GqlFindingActionType;
  title: string;
  description: string;
  resolution?: string | null;
  signatureHash: string;
  userResponse?: string | null;
  detectedAt: string;
  resolvedAt?: string | null;
  resolvedInSession?: number | null;
  updatedAt: string;
  codeContext?: {
    file?: string | null;
    line?: number | null;
    column?: number | null;
    snippet?: string | null;
  } | null;
};

export type TaskRunsQueryVariables = Exact<{
  limit?: InputMaybe<Scalars["Int"]["input"]>;
  workflowType?: InputMaybe<Scalars["String"]["input"]>;
}>;

export type TaskRunsQuery = {
  taskRuns: Array<{
    id: string;
    taskName: string;
    prompt?: string | null;
    taskType: string;
    status: string;
    sessionsCount: number;
    maxSessions?: number | null;
    autoContinue: boolean;
    errorMessage?: string | null;
    configId?: string | null;
    workflowName?: string | null;
    workflowId?: string | null;
    summary?: string | null;
    goalAchieved?: boolean | null;
    remainingWork?: string | null;
    workflowType?: string | null;
    parentTaskRunId?: string | null;
    rootTaskRunId?: string | null;
    depth: number;
    isReflection: boolean;
    isFollowUp: boolean;
    isFixer: boolean;
    isMetaOptimizer: boolean;
    createdAt: string;
    updatedAt: string;
    completedAt?: string | null;
  }>;
};

export type TaskRunQueryVariables = Exact<{
  id: Scalars["String"]["input"];
}>;

export type TaskRunQuery = {
  taskRun?: {
    id: string;
    taskName: string;
    prompt?: string | null;
    taskType: string;
    status: string;
    sessionsCount: number;
    maxSessions?: number | null;
    autoContinue: boolean;
    errorMessage?: string | null;
    configId?: string | null;
    workflowName?: string | null;
    workflowId?: string | null;
    summary?: string | null;
    goalAchieved?: boolean | null;
    remainingWork?: string | null;
    workflowType?: string | null;
    parentTaskRunId?: string | null;
    rootTaskRunId?: string | null;
    depth: number;
    isReflection: boolean;
    isFollowUp: boolean;
    isFixer: boolean;
    isMetaOptimizer: boolean;
    createdAt: string;
    updatedAt: string;
    completedAt?: string | null;
  } | null;
};

export type RunningTaskRunsQueryVariables = Exact<{ [key: string]: never }>;

export type RunningTaskRunsQuery = {
  runningTaskRuns: Array<{
    id: string;
    taskName: string;
    prompt?: string | null;
    taskType: string;
    status: string;
    sessionsCount: number;
    maxSessions?: number | null;
    autoContinue: boolean;
    errorMessage?: string | null;
    configId?: string | null;
    workflowName?: string | null;
    workflowId?: string | null;
    summary?: string | null;
    goalAchieved?: boolean | null;
    remainingWork?: string | null;
    workflowType?: string | null;
    parentTaskRunId?: string | null;
    rootTaskRunId?: string | null;
    depth: number;
    isReflection: boolean;
    isFollowUp: boolean;
    isFixer: boolean;
    isMetaOptimizer: boolean;
    createdAt: string;
    updatedAt: string;
    completedAt?: string | null;
  }>;
};

export type WorkflowsQueryVariables = Exact<{ [key: string]: never }>;

export type WorkflowsQuery = {
  workflows: Array<{
    id: string;
    name: string;
    description: string;
    category: string;
    tags: Array<string>;
    maxIterations?: number | null;
    timeoutSeconds?: number | null;
    provider?: string | null;
    model?: string | null;
    isFavorite: boolean;
    multiAgentMode: boolean;
    workflowArchitecture?: string | null;
    stageCount: number;
    createdAt: string;
    updatedAt: string;
  }>;
};

export type WorkflowQueryVariables = Exact<{
  id: Scalars["String"]["input"];
}>;

export type WorkflowQuery = {
  workflow?: {
    id: string;
    name: string;
    description: string;
    category: string;
    tags: Array<string>;
    setupSteps: unknown;
    verificationSteps: unknown;
    agenticSteps: unknown;
    completionSteps: unknown;
    maxIterations?: number | null;
    timeoutSeconds?: number | null;
    provider?: string | null;
    model?: string | null;
    isFavorite: boolean;
    multiAgentMode: boolean;
    reflectionMode: boolean;
    approvalGate: boolean;
    stopOnFailure: boolean;
    useWorktree: boolean;
    strictCwd: boolean;
    enforceTokenBudget: boolean;
    workflowArchitecture?: string | null;
    stages: unknown;
    createdAt: string;
    updatedAt: string;
  } | null;
};

export type FindingsQueryVariables = Exact<{
  taskRunId: Scalars["String"]["input"];
}>;

export type FindingsQuery = {
  findings: Array<{
    id: string;
    taskRunId: string;
    sessionNum: number;
    category: GqlFindingCategory;
    severity: GqlFindingSeverity;
    status: GqlFindingStatus;
    actionType: GqlFindingActionType;
    title: string;
    description: string;
    resolution?: string | null;
    signatureHash: string;
    userResponse?: string | null;
    detectedAt: string;
    resolvedAt?: string | null;
    resolvedInSession?: number | null;
    updatedAt: string;
    codeContext?: {
      file?: string | null;
      line?: number | null;
      column?: number | null;
      snippet?: string | null;
    } | null;
  }>;
};

export type FindingSummaryQueryVariables = Exact<{
  taskRunId: Scalars["String"]["input"];
}>;

export type FindingSummaryQuery = {
  findingSummary: {
    taskRunId: string;
    total: number;
    byCategory: unknown;
    bySeverity: unknown;
    byStatus: unknown;
    needsInputCount: number;
    resolvedCount: number;
    outstandingCount: number;
  };
};

export type TaskRunOutputQueryVariables = Exact<{
  id: Scalars["String"]["input"];
  cursor?: InputMaybe<Scalars["String"]["input"]>;
  limit?: InputMaybe<Scalars["Int"]["input"]>;
}>;

export type TaskRunOutputQuery = {
  taskRunOutput: {
    taskRunId: string;
    content: string;
    totalLength: number;
    page: {
      count: number;
      limit: number;
      shown: number;
      total?: number | null;
      truncated?: boolean | null;
      boundKind: GqlBoundKind;
      nextCursor?: string | null;
      available: boolean;
      enumerateVia?: string | null;
    };
  };
};

export type RunnerStatusQueryVariables = Exact<{ [key: string]: never }>;

export type RunnerStatusQuery = {
  runnerStatus: {
    instanceName?: string | null;
    apiPort: number;
    executorRunning: boolean;
    executorState: string;
    configLoaded: boolean;
    configPath?: string | null;
    aiAnalysisRunning: boolean;
  };
};

export type OrchestrationLoopStatusQueryVariables = Exact<{ [key: string]: never }>;

export type OrchestrationLoopStatusQuery = {
  orchestrationLoopStatus: {
    running: boolean;
    phase: string;
    currentIteration: number;
    startedAt?: string | null;
    error?: string | null;
  };
};

export type UiBridgeHealthQueryVariables = Exact<{ [key: string]: never }>;

export type UiBridgeHealthQuery = {
  uiBridgeHealth: {
    responsive: boolean;
    lastHeartbeat: string;
    heartbeatAgeMs: string;
    uptimeSeconds: string;
    pendingRequests: number;
    circuitBreaker: CircuitBreakerState;
    semaphoreAvailable: number;
  };
};

export type StopTaskRunMutationVariables = Exact<{
  id: Scalars["String"]["input"];
}>;

export type StopTaskRunMutation = { stopTaskRun: boolean };

export type PauseTaskRunMutationVariables = Exact<{
  id: Scalars["String"]["input"];
}>;

export type PauseTaskRunMutation = { pauseTaskRun: boolean };

export type UnpauseTaskRunMutationVariables = Exact<{
  id: Scalars["String"]["input"];
}>;

export type UnpauseTaskRunMutation = { unpauseTaskRun: boolean };

export type DeleteTaskRunMutationVariables = Exact<{
  id: Scalars["String"]["input"];
}>;

export type DeleteTaskRunMutation = { deleteTaskRun: boolean };

export type CreateTaskRunMutationVariables = Exact<{
  input: CreateTaskRunInput;
}>;

export type CreateTaskRunMutation = {
  createTaskRun: {
    id: string;
    taskName: string;
    prompt?: string | null;
    taskType: string;
    status: string;
    sessionsCount: number;
    maxSessions?: number | null;
    autoContinue: boolean;
    errorMessage?: string | null;
    configId?: string | null;
    workflowName?: string | null;
    workflowId?: string | null;
    summary?: string | null;
    goalAchieved?: boolean | null;
    remainingWork?: string | null;
    workflowType?: string | null;
    parentTaskRunId?: string | null;
    rootTaskRunId?: string | null;
    depth: number;
    isReflection: boolean;
    isFollowUp: boolean;
    isFixer: boolean;
    isMetaOptimizer: boolean;
    createdAt: string;
    updatedAt: string;
    completedAt?: string | null;
  };
};

export type RunWorkflowMutationVariables = Exact<{
  workflowId: Scalars["String"]["input"];
  prompt?: InputMaybe<Scalars["String"]["input"]>;
}>;

export type RunWorkflowMutation = {
  runWorkflow: {
    id: string;
    taskName: string;
    prompt?: string | null;
    taskType: string;
    status: string;
    sessionsCount: number;
    maxSessions?: number | null;
    autoContinue: boolean;
    errorMessage?: string | null;
    configId?: string | null;
    workflowName?: string | null;
    workflowId?: string | null;
    summary?: string | null;
    goalAchieved?: boolean | null;
    remainingWork?: string | null;
    workflowType?: string | null;
    parentTaskRunId?: string | null;
    rootTaskRunId?: string | null;
    depth: number;
    isReflection: boolean;
    isFollowUp: boolean;
    isFixer: boolean;
    isMetaOptimizer: boolean;
    createdAt: string;
    updatedAt: string;
    completedAt?: string | null;
  };
};

export type UpdateFindingStatusMutationVariables = Exact<{
  input: UpdateFindingStatusInput;
}>;

export type UpdateFindingStatusMutation = { updateFindingStatus: boolean };

export type RespondToFindingMutationVariables = Exact<{
  findingId: Scalars["String"]["input"];
  response: Scalars["String"]["input"];
}>;

export type RespondToFindingMutation = { respondToFinding: boolean };

export type DeleteWorkflowMutationVariables = Exact<{
  id: Scalars["String"]["input"];
}>;

export type DeleteWorkflowMutation = { deleteWorkflow: boolean };

export type UiBridgeHealthStreamSubscriptionVariables = Exact<{
  intervalMs?: InputMaybe<Scalars["Int"]["input"]>;
}>;

export type UiBridgeHealthStreamSubscription = {
  uiBridgeHealthStream: {
    responsive: boolean;
    lastHeartbeat: string;
    heartbeatAgeMs: string;
    uptimeSeconds: string;
    pendingRequests: number;
    circuitBreaker: CircuitBreakerState;
    semaphoreAvailable: number;
  };
};

export type RunnerEventsSubscriptionVariables = Exact<{
  filter?: InputMaybe<Array<Scalars["String"]["input"]> | Scalars["String"]["input"]>;
}>;

export type RunnerEventsSubscription = {
  runnerEvents:
    | { taskRunId: string; chunk: string; accumulatedLength: number }
    | { finding: unknown }
    | { finding: unknown }
    | { eventType: string; data: unknown }
    | {
        taskRunId: string;
        workflowStage: string;
        iteration?: number | null;
        phase: string;
        stateData?: unknown | null;
      }
    | {
        taskRunId: string;
        stepIndex: number;
        stepName: string;
        status: string;
        details?: unknown | null;
        timestamp: string;
      }
    | {
        taskRunId: string;
        status: string;
        iteration?: number | null;
        details?: unknown | null;
        timestamp: string;
      }
    | Record<PropertyKey, never>;
};

export type TaskRunProgressSubscriptionVariables = Exact<{
  taskRunId: Scalars["String"]["input"];
}>;

export type TaskRunProgressSubscription = {
  taskRunProgress:
    | { taskRunId: string; chunk: string; accumulatedLength: number }
    | { eventType: string; data: unknown }
    | {
        taskRunId: string;
        workflowStage: string;
        iteration?: number | null;
        phase: string;
        stateData?: unknown | null;
      }
    | {
        taskRunId: string;
        stepIndex: number;
        stepName: string;
        status: string;
        details?: unknown | null;
        timestamp: string;
      }
    | {
        taskRunId: string;
        status: string;
        iteration?: number | null;
        details?: unknown | null;
        timestamp: string;
      }
    | Record<PropertyKey, never>;
};

export type FindingUpdatesSubscriptionVariables = Exact<{
  taskRunId: Scalars["String"]["input"];
  intervalMs?: InputMaybe<Scalars["Int"]["input"]>;
}>;

export type FindingUpdatesSubscription = {
  findingUpdates: Array<{
    id: string;
    taskRunId: string;
    sessionNum: number;
    category: GqlFindingCategory;
    severity: GqlFindingSeverity;
    status: GqlFindingStatus;
    actionType: GqlFindingActionType;
    title: string;
    description: string;
    resolution?: string | null;
    signatureHash: string;
    userResponse?: string | null;
    detectedAt: string;
    resolvedAt?: string | null;
    resolvedInSession?: number | null;
    updatedAt: string;
    codeContext?: {
      file?: string | null;
      line?: number | null;
      column?: number | null;
      snippet?: string | null;
    } | null;
  }>;
};

export type OrchestrationLoopStatusStreamSubscriptionVariables = Exact<{
  intervalMs?: InputMaybe<Scalars["Int"]["input"]>;
}>;

export type OrchestrationLoopStatusStreamSubscription = {
  orchestrationLoopStatusStream: {
    running: boolean;
    phase: string;
    currentIteration: number;
    startedAt?: string | null;
    error?: string | null;
  };
};

export type CostEventsSubscriptionVariables = Exact<{
  taskRunId?: InputMaybe<Scalars["String"]["input"]>;
}>;

export type CostEventsSubscription = {
  costEvents:
    | {
        taskRunId: string;
        remainingFraction: number;
        totalCostUsd: number;
        budgetLimitUsd: number;
        message: string;
        timestamp: string;
      }
    | {
        taskRunId: string;
        costUsd: number;
        meanCostUsd: number;
        stdDev: number;
        zScore: number;
        message: string;
        timestamp: string;
      }
    | {
        taskRunId: string;
        phase: string;
        iteration?: number | null;
        inputTokens: string;
        outputTokens: string;
        cacheCreationTokens: string;
        cacheReadTokens: string;
        costUsd: number;
        cumulativeCostUsd: number;
        cacheHitRate: number;
        timestamp: string;
      };
};
