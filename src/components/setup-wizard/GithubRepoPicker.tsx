import { useState, useCallback, useEffect, useMemo, useRef } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import { openUrl } from "@tauri-apps/plugin-opener";
import {
  resolveSignInDecision,
  type SavedBackendStatus,
  type SignInDecision,
} from "@/lib/savedBackendUrl";
import { useGateSignInFallback, type GateSignInFallbackState } from "@/hooks/useGateSignInFallback";
import { useRefreshOnSettle, useSavedBackendStatus } from "@/hooks/useSavedBackendStatus";
import { SignInFallbackNotice } from "@/components/SignInFallbackNotice";
import { SignInTargetLine } from "@/components/SignInTargetLine";
import {
  NO_BROWSER_HINT,
  PendingSignInNotice,
  isSignInCancelled,
} from "@/components/PendingSignInNotice";
import {
  FolderOpen,
  Search,
  Loader2,
  Lock,
  Globe,
  GitBranch,
  CheckSquare,
  Square,
  Download,
  AlertCircle,
  ExternalLink,
  LogIn,
} from "lucide-react";

/** `true` when a raw `github_list_repos` failure is an authentication failure the
 *  user can clear by signing in again (as opposed to a network/tenant/backend
 *  fault). Drives whether the error view offers the sign-in button. */
export function isAuthLoadError(raw: string): boolean {
  return raw.includes("401");
}

/** Tauri event the runner emits when a `qontinui://github-connected` deep-link
 *  claim finishes, either way. Name and payload mirror
 *  `wake_handler::GITHUB_CONNECT_RESULT_EVENT` (`src-tauri/src/wake_handler.rs`). */
export const GITHUB_CONNECT_RESULT_EVENT = "github-connect-result";

export interface GithubConnectResult {
  ok: boolean;
  message: string;
}

/** Narrow an untrusted event payload to the `{ ok, message }` contract. The
 *  runner is the only emitter, but a shape check here means a drifted payload
 *  renders as "no result" rather than as `undefined` in the UI. */
export function parseGithubConnectResult(payload: unknown): GithubConnectResult | null {
  if (typeof payload !== "object" || payload === null) return null;
  const { ok, message } = payload as Record<string, unknown>;
  if (typeof ok !== "boolean" || typeof message !== "string") return null;
  return { ok, message };
}

/** Map a raw `github_list_repos` failure message to a specific, actionable headline.
 *  Order matters: check the most specific signals first. */
export function classifyLoadError(raw: string): string {
  if (isAuthLoadError(raw)) {
    return "Your Qontinui sign-in has expired. Sign in again to continue.";
  }
  if (raw.includes("403")) {
    return "Your account isn't authorized for this workspace's GitHub connection. (Couldn't resolve your tenant.)";
  }
  if (raw.includes("Failed to reach")) {
    return "Couldn't reach Qontinui. Check your connection and retry.";
  }
  return "Couldn't load your GitHub repositories.";
}

/** The mutually-exclusive top-level render states of the picker, in precedence order. */
export type GithubPickerView = "loading" | "error" | "signed_out" | "not_connected" | "connected";

/** Single source of truth for which top-level view the picker renders.
 *  Precedence MUST match the component's early-return order: loading → error →
 *  signed_out → not_connected → connected. In particular a thrown load failure
 *  (`loadError != null`) wins over `!signedIn`/`!connected` so an auth error never
 *  collapses to the "Connect GitHub" CTA. */
export function deriveGithubPickerView(s: {
  loading: boolean;
  loadError: string | null;
  signedIn: boolean;
  connected: boolean;
}): GithubPickerView {
  if (s.loading) return "loading";
  if (s.loadError != null) return "error";
  if (!s.signedIn) return "signed_out";
  if (!s.connected) return "not_connected";
  return "connected";
}

/** Wizard-internal project shape (mirrors ProjectStep's `Project`). */
interface Project {
  path: string;
  name: string;
  type: string;
  manifest: string;
}

/** Wire shape of `github_list_repos` (Tauri command → web backend). */
interface RepoListResponse {
  signed_in: boolean;
  connected: boolean;
  repos: GhRepo[];
}

interface GhRepo {
  nameWithOwner: string;
  description: string;
  isPrivate: boolean;
  updatedAt: string;
  language: string | null;
}

interface GithubRepoPickerProps {
  /** Called with the detected projects after each repo is successfully cloned. */
  onProjectsCloned: (projects: Project[]) => void;
}

/**
 * GitHub repository picker for the setup wizard's Projects step.
 *
 * Reuses the GitHub App connection the user already made during qontinui
 * onboarding — NOT a local `gh` login or a pasted token. The `github_list_repos`
 * and `github_clone_repo` Tauri commands (see
 * `src-tauri/src/commands/setup_wizard.rs`) call the qontinui-web backend with
 * the runner's Cognito bearer; web proxies to coord, which owns the GitHub App
 * key, lists the tenant's installation repos, and mints a repo-scoped short-TTL
 * clone token. The runner never stores a long-lived GitHub credential.
 *
 * Three gate states drive the UI: not signed in → sign-in button; signed in but
 * the App isn't installed → "connect your GitHub" CTA; connected → the picker.
 *
 * The sign-in button matters more than it looks: the wizard renders BEFORE the
 * LoginScreen (`App.tsx` short-circuits on `setupCompleted === false`), so on a
 * fresh install nothing in the wizard had ever established a Cognito session and
 * this step's only advice was "Settings → Account" — a screen unreachable until
 * setup finishes. That made "Clone from GitHub" impossible to complete on first
 * run. Signing in here drives the same `cognito_sign_in` command LoginScreen
 * does (which also promotes the runner to Tier 2), then re-loads the repo list.
 *
 * After a repo clones, we scan its root (`scan_workspace_for_setup`, depth 1) to
 * detect the project type/manifest so it flows into the rest of the wizard like
 * a locally-discovered project. If detection turns up nothing we fall back to a
 * generic entry for the repo root.
 */
export function GithubRepoPicker({ onProjectsCloned }: GithubRepoPickerProps) {
  const [signedIn, setSignedIn] = useState(true);
  const [connected, setConnected] = useState(false);
  const [repos, setRepos] = useState<GhRepo[]>([]);
  const [loading, setLoading] = useState(true);
  /** Load-time failure surface (thrown `github_list_repos` — auth/coord/network).
   *  SEPARATE from the clone-failure `error` state below, which belongs only to
   *  the connected picker view. */
  const [loadError, setLoadError] = useState<string | null>(null);

  const [filter, setFilter] = useState("");
  const [selectedRepos, setSelectedRepos] = useState<string[]>([]);
  const [destParent, setDestParent] = useState("");

  const [cloning, setCloning] = useState(false);
  const [cloneProgress, setCloneProgress] = useState<string | null>(null);
  const [clonedRepos, setClonedRepos] = useState<string[]>([]);
  const [error, setError] = useState<string | null>(null);

  /** In-flight `cognito_sign_in`, and its failure message. Owned by the
   *  signed_out / auth-error views only. */
  const [signingIn, setSigningIn] = useState(false);
  const [signInError, setSignInError] = useState<string | null>(null);

  /** Outcome of the last runner-native connect (the `github-connected` deep
   *  link), surfaced in the not_connected / connected views. Cleared when the
   *  user starts another connect. */
  const [connectResult, setConnectResult] = useState<GithubConnectResult | null>(null);
  /** In-flight `github_connect_url` + browser open. The command now round-trips
   *  to coord for a connect-state token, so the button is disabled meanwhile:
   *  a second click would open a second browser tab whose flow can no longer
   *  complete (the runner keeps one pending nonce — last click wins). */
  const [connecting, setConnecting] = useState(false);
  /** Same guard as `connecting`, but read synchronously: a ref latch does not
   *  depend on React having flushed the `disabled` attribute before a second
   *  click event dispatches. */
  const connectingRef = useRef(false);

  const loadRepos = useCallback(async (): Promise<RepoListResponse | null> => {
    setLoading(true);
    setError(null);
    try {
      const result = await invoke<RepoListResponse>("github_list_repos");
      setSignedIn(result.signed_in);
      setConnected(result.connected);
      setRepos(result.repos ?? []);
      setLoadError(null);
      return result;
    } catch (err) {
      // Do NOT rely on the stale signedIn/connected values to pick a branch —
      // the explicit loadError branch owns rendering on a thrown failure.
      console.error("loadRepos failed:", err);
      setLoadError(`${err}`);
      return null;
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    // eslint-disable-next-line react-hooks/set-state-in-effect -- one-shot data load on mount
    void loadRepos();
  }, [loadRepos]);

  // P2 runner-native connect: the runner completes the claim itself when the
  // `qontinui://github-connected` deep link arrives and reports the outcome on
  // this event. The focus/visibility re-check below fires when the OS brings
  // the window forward, which is BEFORE the async claim finishes, so without
  // this listener a successful claim still showed "Connect GitHub" until the
  // user clicked refresh — and a failed one (expired flow, sign-in needed,
  // coord refusal) was only ever logged.
  useEffect(() => {
    let unlisten: (() => void) | null = null;
    let cancelled = false;
    const subscribe = async () => {
      try {
        const fn = await listen<unknown>(GITHUB_CONNECT_RESULT_EVENT, (event) => {
          const result = parseGithubConnectResult(event.payload);
          if (!result) return;
          setConnectResult(result);
          if (result.ok) void loadRepos();
        });
        // Unmounted (or StrictMode re-ran the effect) before `listen` resolved.
        if (cancelled) fn();
        else unlisten = fn;
      } catch {
        // Outside Tauri (tests, storybook) there is no event bus — the picker
        // still works through the manual refresh.
      }
    };
    void subscribe();
    return () => {
      cancelled = true;
      if (unlisten) unlisten();
    };
  }, [loadRepos]);

  // --- §4.3 refresh + auto-detect --------------------------------------------
  // Bounded poll after the user clicks "I've connected — refresh": re-check a few
  // times with backoff and stop as soon as the App reports connected. Cancellable.
  const pollTimers = useRef<ReturnType<typeof setTimeout>[]>([]);
  const clearPoll = useCallback(() => {
    for (const t of pollTimers.current) clearTimeout(t);
    pollTimers.current = [];
  }, []);
  const startConnectPoll = useCallback(() => {
    clearPoll();
    // Cumulative wall-clock offsets giving 2s / 4s / 8s gaps between attempts.
    const offsets = [2000, 6000, 14000];
    for (const offset of offsets) {
      const timer = setTimeout(() => {
        void loadRepos().then((result) => {
          if (result?.connected) clearPoll();
        });
      }, offset);
      pollTimers.current.push(timer);
    }
  }, [loadRepos, clearPoll]);

  // Stop polling once connected, and always on unmount.
  useEffect(() => {
    if (connected) clearPoll();
  }, [connected, clearPoll]);
  useEffect(() => clearPoll, [clearPoll]);

  // While the App isn't connected, auto-re-check whenever the window regains
  // focus or the tab becomes visible — so a browser-side connect is detected
  // without the user guessing. Guarded to the not_connected view to avoid
  // spamming the backend from the picker.
  const notConnectedView =
    deriveGithubPickerView({ loading, loadError, signedIn, connected }) === "not_connected";
  useEffect(() => {
    if (!notConnectedView) return;
    const recheck = () => {
      void loadRepos();
    };
    const onVisibility = () => {
      if (document.visibilityState === "visible") recheck();
    };
    window.addEventListener("focus", recheck);
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      window.removeEventListener("focus", recheck);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [notConnectedView, loadRepos]);

  const filteredRepos = useMemo(() => {
    const q = filter.trim().toLowerCase();
    if (!q) return repos;
    return repos.filter(
      (r) =>
        r.nameWithOwner.toLowerCase().includes(q) ||
        (r.description ?? "").toLowerCase().includes(q),
    );
  }, [repos, filter]);

  const pickDestination = useCallback(async () => {
    try {
      const selected = await open({ directory: true, multiple: false });
      if (selected) {
        setDestParent(selected as string);
        setError(null);
      }
    } catch (err) {
      console.error("pickDestination failed:", err);
      setError(`Failed to open folder picker: ${err}`);
    }
  }, []);

  const toggleRepo = useCallback((nameWithOwner: string) => {
    setSelectedRepos((prev) =>
      prev.includes(nameWithOwner)
        ? prev.filter((r) => r !== nameWithOwner)
        : [...prev, nameWithOwner],
    );
  }, []);

  // Open the login-gated qontinui.io connect page (NOT the raw GitHub App
  // install URL) in the system browser. The backend derives the URL from the
  // configured web origin; the page guarantees a signed-in qontinui.io session
  // so the post-install claim binds the org to the user's tenant. On failure,
  // surface it in the same error panel rather than silently doing nothing.
  //
  // `github_connect_url` also mints the coord connect-state the runner will
  // claim with, so it can fail (not signed in, coord unreachable) — that
  // failure belongs in the same panel, before the browser ever opens.
  const openConnect = useCallback(async () => {
    if (connectingRef.current) return;
    connectingRef.current = true;
    setConnecting(true);
    setConnectResult(null);
    setError(null);
    try {
      const url = await invoke<string>("github_connect_url");
      await openUrl(url);
    } catch (err) {
      console.error("openConnect failed:", err);
      setError(`Couldn't open the GitHub connect page: ${err}`);
    } finally {
      connectingRef.current = false;
      setConnecting(false);
    }
  }, []);

  /**
   * Sign in to Qontinui without leaving the wizard (Cognito Hosted-UI PKCE in
   * the system browser — the same `cognito_sign_in` command LoginScreen drives).
   * The command promotes the runner to Tier 2 server-side; we dispatch
   * `runner-tier-changed` so AuthProvider re-checks, then re-load the repo list
   * so the picker advances to not_connected / connected on its own.
   */
  const signInTo = useCallback(
    async (_action: null, backendUrl: string) => {
      setSigningIn(true);
      setSignInError(null);
      try {
        await invoke("cognito_sign_in", { backendUrl });
        window.dispatchEvent(new CustomEvent("runner-tier-changed"));
        await loadRepos();
      } catch (err) {
        // The user's own Cancel (from the pending-sign-in notice) is not a failure.
        if (!isSignInCancelled(err)) {
          console.error("Sign-in failed:", err);
          setSignInError(`${err}`);
        }
      } finally {
        setSigningIn(false);
      }
    },
    [loadRepos],
  );

  // An unbounded sign-in target (the saved settings could not be read, even
  // after one re-read) starts no sign-in; SignInButton renders the choice.
  const fallback = useGateSignInFallback<null>(signInTo);
  const { withhold: withholdSignIn, clear: clearSignInFallback } = fallback;
  // The saved-backend status SignInButton's "Signs in to" line is drawn from.
  // Display only: `signIn` decides its target afresh, never from this. Read
  // HERE, not inside SignInButton, because the post-sign-in `loadRepos`
  // toggles the view through "loading", which remounts SignInButton; held
  // here, the read survives that and re-reads exactly once per settle. It is
  // re-read on `web-integration-changed` and whenever a sign-in settles
  // (`signIn`, or one held and run from the fallback notice):
  // the event `finalize_signed_in` emits after rewriting the saved URL may land
  // after the settle.
  const {
    decisionStatus,
    refresh: refreshSavedStatus,
    refreshing: savedStatusRefreshing,
  } = useSavedBackendStatus();
  useRefreshOnSettle(signingIn, fallback.fallback !== null, refreshSavedStatus);
  // The decision of the click whose sign-in is IN FLIGHT, and only while it
  // is (cleared in `signIn`'s `finally`), which SignInButton's "Signs in to"
  // line shows. Then no line until the settle re-read answers
  // (`savedStatusRefreshing`), and after that the re-read status drives it.
  const [inFlight, setInFlight] = useState<SignInDecision | null>(null);

  const signIn = useCallback(async () => {
    setSigningIn(true);
    setSignInError(null);
    clearSignInFallback();
    // Same target LoginScreen uses (see savedBackendUrl.ts): the command
    // writes the URL it signed in against back into settings. Never rejects.
    const decision = await resolveSignInDecision("gate");
    setInFlight(decision);
    try {
      if (!decision.bounded) {
        // No sign-in is in flight: "Opening browser…" and PendingSignInNotice
        // both read `signingIn`.
        setSigningIn(false);
        withholdSignIn(decision, null);
        return;
      }
      await signInTo(null, decision.target);
    } finally {
      setInFlight(null);
    }
  }, [signInTo, withholdSignIn, clearSignInFallback]);

  const cloneSelected = useCallback(async () => {
    if (selectedRepos.length === 0 || !destParent) return;
    setCloning(true);
    setError(null);
    const failures: string[] = [];
    const succeeded: string[] = [];

    for (const repo of selectedRepos) {
      if (clonedRepos.includes(repo)) continue;
      setCloneProgress(`Cloning ${repo}…`);
      try {
        const { path, name } = await invoke<{ path: string; name: string }>("github_clone_repo", {
          repo,
          destParent,
        });

        // Detect the project type from the freshly cloned tree so it flows
        // through the wizard like any locally-scanned project.
        let projects: Project[] = [];
        try {
          projects = await invoke<Project[]>("scan_workspace_for_setup", {
            path,
            maxDepth: 1,
          });
        } catch {
          projects = [];
        }
        if (projects.length === 0) {
          projects = [{ path, name, type: "unknown", manifest: "" }];
        }

        onProjectsCloned(projects);
        succeeded.push(repo);
      } catch (err) {
        failures.push(`${repo}: ${err}`);
      }
    }

    setCloneProgress(null);
    setCloning(false);
    if (succeeded.length > 0) {
      setClonedRepos((prev) => [...prev, ...succeeded]);
      setSelectedRepos((prev) => prev.filter((r) => !succeeded.includes(r)));
    }
    if (failures.length > 0) {
      setError(`Some clones failed:\n${failures.join("\n")}`);
    }
  }, [selectedRepos, destParent, clonedRepos, onProjectsCloned]);

  // --- Render states ---------------------------------------------------------
  // `view` is the single source of truth for which top-level block renders; the
  // early-returns below simply realize each state's markup. See
  // deriveGithubPickerView for the precedence contract.
  const view = deriveGithubPickerView({ loading, loadError, signedIn, connected });

  if (view === "loading") {
    return (
      <div className="flex items-center justify-center gap-2 py-8 text-muted-foreground">
        <Loader2 className="w-4 h-4 animate-spin" />
        Loading your GitHub repositories…
      </div>
    );
  }

  if (view === "error") {
    // Classify the raw backend detail into a specific, actionable headline while
    // always preserving the raw message (muted) for support diagnosis. This is
    // the failure surface — distinct from the genuine "not connected" CTA below.
    // `view === "error"` implies loadError is non-null (see deriveGithubPickerView).
    const headline = classifyLoadError(loadError ?? "");
    return (
      <div className="panel border-red-500/30 bg-red-500/10 p-4 max-w-xl mx-auto w-full flex flex-col gap-3">
        <div className="flex gap-3">
          <AlertCircle className="w-5 h-5 text-red-400 shrink-0 mt-0.5" />
          <div className="text-sm min-w-0">
            <div className="font-medium mb-1 text-red-300">{headline}</div>
            <p className="text-xs text-muted-foreground break-words whitespace-pre-wrap">
              {loadError}
            </p>
          </div>
        </div>
        <div className="flex gap-2">
          <button
            className="btn-secondary flex items-center gap-2"
            onClick={() => void loadRepos()}
          >
            <Loader2 className="w-4 h-4" />
            Retry
          </button>
          {/* An expired session can't be retried away — offer the fix itself.
              Same reason as the signed_out view: "Settings → Account" does not
              exist yet while the wizard owns the viewport. */}
          {isAuthLoadError(loadError ?? "") && (
            <SignInButton
              signingIn={signingIn}
              onSignIn={signIn}
              fallback={fallback}
              inFlight={inFlight}
              savedStatus={decisionStatus}
              savedStatusRefreshing={savedStatusRefreshing}
            />
          )}
        </div>
        <PendingSignInNotice active={signingIn} noBrowserHint={NO_BROWSER_HINT.setupWizard} />
        {signInError && (
          <p className="text-xs text-red-300 break-words whitespace-pre-wrap">{signInError}</p>
        )}
      </div>
    );
  }

  if (view === "signed_out") {
    return (
      <div className="panel border-amber-500/30 bg-amber-500/10 p-4 max-w-xl mx-auto w-full flex flex-col gap-3">
        <div className="flex gap-3">
          <AlertCircle className="w-5 h-5 text-amber-400 shrink-0 mt-0.5" />
          <div className="text-sm">
            <div className="font-medium mb-1">Sign in to browse your repositories</div>
            <p className="text-muted-foreground">
              Cloning from GitHub uses your Qontinui account. A secure browser window opens to sign
              in, then returns you here — you can also skip this step and clone later.
            </p>
          </div>
        </div>
        <SignInButton
          signingIn={signingIn}
          onSignIn={signIn}
          fallback={fallback}
          inFlight={inFlight}
          savedStatus={decisionStatus}
          savedStatusRefreshing={savedStatusRefreshing}
        />
        <PendingSignInNotice active={signingIn} noBrowserHint={NO_BROWSER_HINT.setupWizard} />
        {signInError && (
          <p className="text-xs text-red-300 break-words whitespace-pre-wrap">{signInError}</p>
        )}
      </div>
    );
  }

  if (view === "not_connected") {
    return (
      <div className="panel border-primary/30 bg-primary/5 p-4 max-w-xl mx-auto w-full flex flex-col gap-3">
        <div className="flex gap-3">
          <GitBranch className="w-5 h-5 text-primary shrink-0 mt-0.5" />
          <div className="text-sm">
            <div className="font-medium mb-1">Connect your GitHub</div>
            <p className="text-muted-foreground">
              Connect the Qontinui GitHub App to your organization or account to browse and clone
              your repositories here. You&apos;ll sign in to Qontinui in your browser to finish
              connecting.
            </p>
          </div>
        </div>
        <div className="flex gap-2">
          <button
            className="btn-primary flex items-center gap-2"
            onClick={() => void openConnect()}
            disabled={connecting}
          >
            {connecting ? (
              <Loader2 className="w-4 h-4 animate-spin" />
            ) : (
              <ExternalLink className="w-4 h-4" />
            )}
            Connect GitHub
          </button>
          <button
            className="btn-secondary flex items-center gap-2"
            onClick={() => {
              void loadRepos();
              startConnectPoll();
            }}
          >
            <Loader2 className="w-4 h-4" />
            I've connected — refresh
          </button>
        </div>
        {/* A failed runner-native claim (expired flow, sign-in needed, coord
            refusal). A successful one re-loads and leaves this view, so only
            failures are ever rendered here. */}
        {connectResult && !connectResult.ok && (
          <p className="text-xs text-red-300 break-words whitespace-pre-wrap">
            {connectResult.message}
          </p>
        )}
        {/* `openConnect` reports into `error`, which the connected view owns;
            without this the mint/open failure it sets was invisible from here. */}
        {error && <p className="text-xs text-red-300 break-words whitespace-pre-wrap">{error}</p>}
      </div>
    );
  }

  return (
    <div className="flex flex-col gap-4 max-w-xl mx-auto w-full">
      {/* Filter */}
      <div className="flex-1 flex items-center gap-2 panel px-3 py-2">
        <Search className="w-4 h-4 text-muted-foreground shrink-0" />
        <input
          type="text"
          className="bg-transparent outline-none text-sm flex-1 min-w-0"
          placeholder="Filter repositories"
          value={filter}
          onChange={(e) => setFilter(e.target.value)}
        />
      </div>

      {/* Repo list */}
      <div className="flex flex-col gap-1.5 max-h-60 overflow-y-auto pr-1">
        {filteredRepos.length === 0 ? (
          <div className="empty-state py-6 text-center text-muted-foreground text-sm">
            No repositories match
          </div>
        ) : (
          filteredRepos.map((repo) => {
            const isSelected = selectedRepos.includes(repo.nameWithOwner);
            const isCloned = clonedRepos.includes(repo.nameWithOwner);
            return (
              <button
                key={repo.nameWithOwner}
                className={`panel-interactive flex items-center gap-3 p-3 text-left transition-colors ${
                  isSelected ? "border-primary/50" : ""
                } ${isCloned ? "opacity-60" : ""}`}
                onClick={() => !isCloned && toggleRepo(repo.nameWithOwner)}
                disabled={isCloned}
              >
                {isCloned ? (
                  <CheckSquare className="w-4 h-4 text-green-400 shrink-0" />
                ) : isSelected ? (
                  <CheckSquare className="w-4 h-4 text-primary shrink-0" />
                ) : (
                  <Square className="w-4 h-4 text-zinc-500 shrink-0" />
                )}
                <div className="flex-1 min-w-0">
                  <div className="font-medium text-sm flex items-center gap-1.5">
                    {repo.isPrivate ? (
                      <Lock className="w-3 h-3 text-amber-400 shrink-0" />
                    ) : (
                      <Globe className="w-3 h-3 text-muted-foreground shrink-0" />
                    )}
                    <span className="truncate">{repo.nameWithOwner}</span>
                    {isCloned && <span className="text-xs text-green-400">cloned</span>}
                  </div>
                  {repo.description && (
                    <div className="text-xs text-muted-foreground truncate">{repo.description}</div>
                  )}
                </div>
                {repo.language && (
                  <span className="badge text-xs text-zinc-400 shrink-0">{repo.language}</span>
                )}
              </button>
            );
          })
        )}
      </div>

      {/* Destination folder */}
      <div className="flex gap-2 items-center">
        <button
          className="btn-secondary flex items-center gap-2 shrink-0"
          onClick={pickDestination}
        >
          <FolderOpen className="w-4 h-4" />
          Clone to…
        </button>
        <div className="flex-1 panel px-3 py-2 text-sm truncate min-w-0">
          {destParent || <span className="text-muted-foreground">No destination selected</span>}
        </div>
      </div>

      {connectResult?.ok && (
        <div className="panel border-green-500/30 bg-green-500/10 p-3 text-sm text-green-300">
          {connectResult.message}
        </div>
      )}

      {error && (
        <div className="panel border-red-500/30 bg-red-500/10 p-3 text-sm text-red-300 whitespace-pre-wrap">
          {error}
        </div>
      )}

      {/* Clone action */}
      <button
        className="btn-primary flex items-center justify-center gap-2"
        onClick={cloneSelected}
        disabled={cloning || selectedRepos.length === 0 || !destParent}
      >
        {cloning ? (
          <>
            <Loader2 className="w-4 h-4 animate-spin" />
            {cloneProgress ?? "Cloning…"}
          </>
        ) : (
          <>
            <Download className="w-4 h-4" />
            Clone {selectedRepos.length > 0 ? `${selectedRepos.length} ` : ""}repositor
            {selectedRepos.length === 1 ? "y" : "ies"}
          </>
        )}
      </button>
    </div>
  );
}

/** The wizard's in-place "Sign in to Qontinui" CTA, shared by the signed_out and
 *  expired-session views so both offer the identical affordance — including
 *  the bounded "Signs in to" line and the unbounded-target notice, rendered
 *  here so both views get them from one place. */
function SignInButton({
  signingIn,
  onSignIn,
  fallback,
  inFlight,
  savedStatus,
  savedStatusRefreshing,
}: {
  signingIn: boolean;
  onSignIn: () => Promise<void>;
  fallback: GateSignInFallbackState<null>;
  /** The decision of the click whose sign-in is in flight, else `null`. */
  inFlight: SignInDecision | null;
  /** The picker's saved-backend status (`useSavedBackendStatus`
   *  `decisionStatus`); display only. */
  savedStatus: SavedBackendStatus | null;
  /** True while the post-settle re-read is pending: `savedStatus` predates
   *  the sign-in that just settled, so no line. */
  savedStatusRefreshing: boolean;
}) {
  return (
    <div className="flex flex-col gap-2 min-w-0">
      <button
        type="button"
        className="btn-primary flex items-center gap-2 self-start"
        onClick={() => void onSignIn()}
        disabled={signingIn || fallback.reading}
        data-testid="wizard-github-sign-in"
      >
        {signingIn ? (
          <>
            <Loader2 className="w-4 h-4 animate-spin" />
            Opening browser…
          </>
        ) : (
          <>
            <LogIn className="w-4 h-4" />
            Sign in to Qontinui
          </>
        )}
      </button>
      <SignInTargetLine
        status={savedStatus}
        inFlight={inFlight}
        busy={signingIn}
        held={fallback.fallback !== null}
        refreshing={savedStatusRefreshing}
      />
      {fallback.fallback && (
        <SignInFallbackNotice
          decision={fallback.fallback.decision}
          reading={fallback.reading}
          onSignInToProduction={() => void fallback.signInToProduction()}
          onRetry={() => void fallback.retry()}
        />
      )}
    </div>
  );
}
