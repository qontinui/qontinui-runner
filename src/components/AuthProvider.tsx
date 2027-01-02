/**
 * AuthProvider.tsx
 *
 * React context provider for authentication state management.
 *
 * Auth is **Cognito-only**: the web backend no longer exposes a local
 * email/password login (`/jwt/login` / `/jwt/refresh` are deleted server-side),
 * so this provider no longer has a `login(email, password)` action and never
 * invokes a `refresh_token` command. Sign-in goes through the runner's Cognito
 * Hosted-UI flow (`cognito_sign_in`, surfaced by `LoginScreen` and
 * `AccountSettings`); the Cognito access token is kept fresh by the Rust-side
 * device-JWT refresher, not by a frontend timer.
 *
 * This provider's job is now just to:
 *   - read auth status (`check_auth_status`) for Tier 2,
 *   - synthesize a local-guest auth for Tier 0/1 (only when the tier is KNOWN),
 *   - HOLD — never downgrade — when the tier is UNKNOWN (settings.json
 *     unreadable): surface `tierUnknown`/`tierError` so the App gate can render a
 *     "cannot determine tier" screen instead of a local-guest shell,
 *   - periodically re-validate Tier-2 status,
 *   - expose `logout`.
 */

import {
  createContext,
  useContext,
  useState,
  useEffect,
  useCallback,
  ReactNode,
  useRef,
} from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { AuthStatus, AuthContextValue } from "../types";
import { useRunnerTier } from "@/hooks/useRunnerTier";
import { AUTH_STATUS_VERDICT_EVENT, AuthProbeLedger } from "@/lib/authProbeLedger";
import { createLogger } from "@/lib/logger";
import { withTimeout } from "@/lib/withTimeout";

// Defensive timeout for the initial-mount Tauri-invoke calls in AuthProvider.
// If the IPC channel is mid-setup on the first webview render and the
// invoke Promise never settles, the effect chain stays stuck. This cap unsticks
// the chain so the existing catch handlers run their normal cleanup.
//
// It MUST exceed the Rust side's own worst case. `check_auth_status` decides
// the verdict from the local keychain, then best-effort-enriches the profile
// over the network under its own `ENRICHMENT_BUDGET` (commands/auth.rs). This
// cap sits comfortably above that budget so a slow-but-successful probe is
// never cut short — the old 5s value was equal to a single one of the
// enrichment's network legs, so ordinary backend latency tripped it.
const AUTH_PROBE_TIMEOUT_MS = 15000;

// Backoff schedule for re-probing after an INDETERMINATE result (timeout /
// IPC error). Capped and repeated at the last value — the runner is useless
// to a Tier-2 operator until auth resolves, so we never stop retrying.
const AUTH_PROBE_RETRY_BACKOFF_MS = [1000, 2000, 4000, 8000, 15000] as const;

// Bounded retry for the FIRST auth probe only (the fast chain in the mount
// effect). Delays are AUTH_PROBE_RETRY_BASE_MS * 2^n → 1s, 2s, 4s across 4
// total attempts. Worst case ~67s (4 x 15s probes + 7s of backoff) — spent in
// the "checking authentication" shell, NOT on the LoginScreen (see
// `authResolving`). Complements the catch-level backoff above: the chain
// bounds the initial loading shell; the catch keeps re-probing after it.
const AUTH_PROBE_MAX_ATTEMPTS = 4;
const AUTH_PROBE_RETRY_BASE_MS = 1000;

// After the bounded chain gives up, keep re-probing on a slow background
// interval. Without this, a signed-in operator whose network was slow for a
// minute at boot is parked on the LoginScreen until they act: the 14-minute
// re-check below is gated on `authStatus?.authenticated` so it never arms, and
// the `runner-tier-changed` listener only fires on a user action.
const AUTH_PROBE_RECOVERY_INTERVAL_MS = 60000;

const log = createLogger("Auth");

// Store context in window to survive HMR reloads
declare global {
  interface Window {
    __AUTH_CONTEXT__?: React.Context<AuthContextValue | null>;
  }
}

// Create context once and store in window to survive HMR reloads
const AuthContext: React.Context<AuthContextValue | null> =
  window.__AUTH_CONTEXT__ ||
  (window.__AUTH_CONTEXT__ = createContext<AuthContextValue | null>(null));

interface AuthProviderProps {
  children: ReactNode;
}

// How often we re-validate the Tier-2 auth status against the backend. The
// Cognito access token itself is refreshed by the Rust device-JWT refresher;
// this interval only re-reads the resulting authenticated/expired verdict.
const AUTH_RECHECK_INTERVAL = 14 * 60 * 1000; // 14 minutes

export function AuthProvider({ children }: AuthProviderProps) {
  // Tier gating — runner-tier-decoupling Phase 1. Tier 0 ("local") and
  // Tier 1 ("local_provider") DO NOT require a qontinui-account session; they
  // boot with a synthesized local-guest auth and never hit the auth backend.
  // Only Tier 2 ("qontinui_account") runs the Cognito status flow.
  const { tier, tierKnown, loading: tierLoading, error: tierError } = useRunnerTier();
  // Three tier states, not two — "unknown" must never collapse into "denied".
  // An unreadable settings.json means we do NOT know the tier, which is a
  // different fact from knowing the tier is local. So:
  //   - `isTier2` is a STRICT true: false unless the tier is KNOWN to be
  //     qontinui_account (a placeholder tier read during a failed load must not
  //     read as Tier 2 — and, symmetrically, must not read as local either).
  //   - `tierUnknown` carries the third state so the App gate can HOLD instead
  //     of silently rendering a Tier-2 runner as a local-guest shell (the
  //     flagship no-silent-downgrade symptom). It is only ever true AFTER the
  //     read retries are exhausted; while a read is still in flight `tierLoading`
  //     is true and this is false.
  const isTier2 = tierKnown && tier === "qontinui_account";
  const tierUnknown = !tierLoading && !tierKnown;

  const [authStatus, setAuthStatus] = useState<AuthStatus | null>(null);
  const [loading, setLoading] = useState(true);
  // "The first probe has not produced a verdict yet." Distinct from `loading`
  // on purpose — see the failsafe effect below, which forces `loading` false
  // after 3s and would otherwise expose the LoginScreen for most of the retry
  // chain. Consumed by the App gate via the context.
  const [authResolving, setAuthResolving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // True while the Tier-2 probe has not yet produced a DEFINITIVE verdict —
  // i.e. every attempt so far timed out or threw. Distinct from `loading`
  // (which the 3s failsafe below force-clears): consumers gate the sign-in
  // screen on this so an indeterminate probe never reads as "signed out".
  const [probeUnresolved, setProbeUnresolved] = useState(true);
  const mountCountRef = useRef(0);
  const refreshCallCountRef = useRef(0);
  const retryTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const retryAttemptRef = useRef(0);
  const [probeLedger] = useState(() => new AuthProbeLedger());
  // Newest probe already in flight when a signed-in verdict was applied (0 when
  // the last verdict was not signed-in). Those probes have nothing left to
  // resolve, so their timeouts must not restart the retry loop.
  const signedInThroughProbeRef = useRef(0);

  // Log mount/unmount
  useEffect(() => {
    mountCountRef.current += 1;
    log.debug(`AuthProvider MOUNTED (mount #${mountCountRef.current})`);
    return () => {
      log.debug(`AuthProvider UNMOUNTED (was mount #${mountCountRef.current})`);
    };
  }, []);

  /**
   * Check authentication status. Called on mount and periodically (Tier 2).
   *
   * A probe that TIMES OUT or throws is INDETERMINATE — it says nothing about
   * whether the runner is signed in. It used to be recorded as
   * `authenticated: false`, which is how a transient IPC/backend stall turned
   * into a sign-out: `check_auth_status` reaches the network to enrich the
   * user profile, the invoke overran the cap, and the App gate
   * (`isTier2 && !authenticated → LoginScreen`) put a fully-signed-in runner
   * on the sign-in screen. Nothing recovered it either — the periodic
   * re-check timer below only arms when already authenticated — so the window
   * stayed there until the operator signed in by hand. A brand-new webview
   * (every pop-out terminal window) probes auth while the app is still
   * booting, which is exactly when the stall is likeliest.
   *
   * So: only a RESOLVED response mutates `authStatus`. An indeterminate one
   * leaves the previous state alone and schedules a backoff retry.
   *
   * The timeout bounds how long we WAIT, not how long an answer stays true. A
   * reply that lands after it is still applied (see `AuthProbeLedger`), and the
   * backend also pushes its verdict as an event, a second route for when
   * command replies stall (coord finding 3943008d).
   */
  const applyVerdict = useCallback(
    (probeId: number, status: AuthStatus, source: "reply" | "event"): boolean => {
      if (!probeLedger.accept(probeId)) {
        log.debug(`Ignoring superseded auth ${source} for probe #${probeId}`);
        return false;
      }
      if (retryTimerRef.current !== null) {
        clearTimeout(retryTimerRef.current);
        retryTimerRef.current = null;
      }
      retryAttemptRef.current = 0;
      signedInThroughProbeRef.current = status.authenticated ? probeLedger.latestIssued : 0;
      setError(null);
      setAuthStatus((prev) =>
        // The event is sent before the profile lookup, so its missing `user`
        // means "not looked up yet". Keep the profile already on screen.
        source === "event" && status.authenticated && prev?.authenticated && !status.user
          ? { ...status, user: prev.user }
          : status,
      );
      setProbeUnresolved(false);
      setAuthResolving(false);
      setLoading(false);
      return true;
    },
    [probeLedger],
  );

  /** True once a failure of `probeId` tells us nothing: the state is settled. */
  const hasNothingToResolve = useCallback(
    (probeId: number) =>
      probeLedger.isSettled(probeId) || probeId <= signedInThroughProbeRef.current,
    [probeLedger],
  );

  const checkAuthStatusRef = useRef<(() => Promise<AuthStatus | null>) | null>(null);

  const checkAuthStatus = useCallback(async () => {
    const probeId = probeLedger.issue();
    log.debug(`checkAuthStatus() called (probe #${probeId})`);
    try {
      setError(null);
      // Applied from the reply itself, not from the race below, so a reply that
      // loses the race still counts.
      const reply = invoke<AuthStatus>("check_auth_status", {
        probeToken: probeLedger.tokenFor(probeId),
      }).then((status) => {
        log.debug("checkAuthStatus() result:", status);
        applyVerdict(probeId, status, "reply");
        return status;
      });
      return await withTimeout(reply, AUTH_PROBE_TIMEOUT_MS, "check_auth_status");
    } catch (err) {
      if (hasNothingToResolve(probeId)) {
        // Another answer already settled the state; only this reply is late.
        log.debug(`Auth probe #${probeId} reply failed after the state was settled:`, err);
        return null;
      }
      // Indeterminate — keep whatever we knew before and try again shortly.
      log.error("Auth status probe failed (indeterminate — will retry):", err);
      setError(err as string);
      const attempt = retryAttemptRef.current;
      retryAttemptRef.current = attempt + 1;
      const delay =
        AUTH_PROBE_RETRY_BACKOFF_MS[Math.min(attempt, AUTH_PROBE_RETRY_BACKOFF_MS.length - 1)];
      if (retryTimerRef.current !== null) clearTimeout(retryTimerRef.current);
      retryTimerRef.current = setTimeout(() => {
        retryTimerRef.current = null;
        void checkAuthStatusRef.current?.();
      }, delay);
      log.debug(`Auth status re-probe scheduled in ${delay}ms (attempt #${attempt + 1})`);
      return null;
    } finally {
      setLoading(false);
    }
  }, [applyVerdict, hasNothingToResolve, probeLedger]);

  // `checkAuthStatus` is stable (its deps never change); publish it for the retry timer,
  // which cannot close over the callback it is defined inside.
  useEffect(() => {
    checkAuthStatusRef.current = checkAuthStatus;
  }, [checkAuthStatus]);

  // Declared before the mount probe so the subscription is requested first. A
  // probe that still beats it is covered by its own reply and by the retries.
  useEffect(() => {
    const unlisten = listen<{ probe_token: string; status: AuthStatus }>(
      AUTH_STATUS_VERDICT_EVENT,
      ({ payload }) => {
        const probeId = probeLedger.idFromToken(payload.probe_token);
        if (probeId !== null) applyVerdict(probeId, payload.status, "event");
      },
    );
    unlisten.catch((err) => log.warn("Could not subscribe to auth verdict events:", err));
    return () => {
      unlisten.then((off) => off()).catch(() => {});
    };
  }, [applyVerdict, probeLedger]);

  // Never leave a retry armed past unmount (pop-out window closed mid-backoff).
  useEffect(
    () => () => {
      if (retryTimerRef.current !== null) clearTimeout(retryTimerRef.current);
    },
    [],
  );

  /**
   * Re-validate authentication. Under Cognito-only auth there is no separate
   * `refresh_token` command — the Cognito access token is refreshed Rust-side
   * by the device-JWT refresher — so this simply re-reads the auth status.
   * Kept in the context (and on the periodic timer) so consumers that want to
   * force a re-check have a stable entry point.
   */
  const refreshAuth = useCallback(async () => {
    refreshCallCountRef.current += 1;
    const callNum = refreshCallCountRef.current;
    log.debug(`refreshAuth() #${callNum} - re-checking auth status`);
    try {
      await checkAuthStatus();
    } catch (err) {
      // Don't destroy the session on a transient status-check failure.
      // `checkAuthStatus` already absorbs its own errors without touching
      // `authStatus`, so this is belt-and-braces: the backend reports
      // `authenticated:false` only when the credential slots are empty or the
      // operator explicitly logged out, and that surfaces on the next render.
      log.warn(`refreshAuth() #${callNum} - status re-check failed (keeping state):`, err);
    }
  }, [checkAuthStatus]);

  /**
   * Apply an operator's sign-out, identified by the id taken when it was
   * REQUESTED. Its reply can be slow enough for the operator to have signed in
   * again meanwhile, so it must not override a newer verdict. A probe issued
   * while it was in flight may have run on either side of it, so ask again.
   */
  const applySignOut = useCallback(
    (signOutId: number) => {
      const probedMeanwhile = probeLedger.latestIssued > signOutId;
      if (probeLedger.accept(signOutId)) {
        signedInThroughProbeRef.current = 0;
        setAuthStatus({ authenticated: false, user: null, device_info: null });
        // Definitive, unlike a failed probe: it must reach the sign-in screen.
        setProbeUnresolved(false);
        setAuthResolving(false);
      }
      setLoading(false);
      if (probedMeanwhile) {
        // A fresh id, so only the re-check can still answer. Needed even when a
        // probe's event outranked the sign-out: that probe's reply is still due.
        probeLedger.accept(probeLedger.issue());
        void checkAuthStatus();
      }
    },
    [checkAuthStatus, probeLedger],
  );

  /**
   * Logout and clear local auth state.
   *
   * This is the DEFAULT logout: the Rust `logout` command clears only the
   * interactive device-JWT session and PRESERVES the Cognito session, so the
   * runner's autonomous terminal AI sessions keep running (the device JWT is
   * re-minted in the background). Use {@link signOutFull} to fully sign out and
   * stop autonomous sessions.
   */
  const logout = useCallback(async () => {
    const signOutId = probeLedger.issue();
    try {
      setLoading(true);
      setError(null);
      await invoke("logout");
    } catch (err) {
      log.error("Logout failed:", err);
      setError(err as string);
    } finally {
      // Even if the backend call failed, clear local state.
      applySignOut(signOutId);
    }
  }, [applySignOut, probeLedger]);

  /**
   * Full sign-out that STOPS autonomous terminal sessions.
   *
   * The Rust `sign_out_full` command clears ALL credentials (device JWT AND the
   * Cognito session, including the long-lived refresh token), so the
   * device-JWT refresher can no longer self-recover and the background daemons
   * stop driving autonomous sessions until an interactive re-login.
   */
  const signOutFull = useCallback(async () => {
    const signOutId = probeLedger.issue();
    try {
      setLoading(true);
      setError(null);
      await invoke("sign_out_full");
    } catch (err) {
      log.error("Full sign-out failed:", err);
      setError(err as string);
      // The credentials may still be on disk — surface the error, but still
      // flip local state so the user is not trapped in a signed-in shell.
      // NOTE: this catch once masked a real bug. `sign_out_full` was never
      // registered in main.rs's `generate_handler!`, so every call threw
      // "Command sign_out_full not found" and the wipe silently never ran,
      // while this branch still reported a clean sign-out. A registration
      // guard now prevents that class (crates/runner-repo-tests/tests/repo_lints/tauri_commands_are_registered.rs).
    } finally {
      // Even if the backend call failed, clear local state.
      applySignOut(signOutId);
    }
  }, [applySignOut, probeLedger]);

  /**
   * Check auth status on mount — Tier 2 only.
   *
   * Tier 0/1 never call `check_auth_status` (the backend short-circuits with
   * `authenticated: false` anyway when tier != QontinuiAccount), so we avoid
   * the round-trip and synthesize a local-guest auth state below.
   */
  useEffect(() => {
    if (tierLoading) return;
    if (!isTier2) return;
    log.debug("useEffect[checkAuthStatus] - checking auth status on mount");
    let cancelled = false;
    let retryTimer: ReturnType<typeof setTimeout> | undefined;

    // The first probe is the one case a failure cannot simply be absorbed:
    // there is no prior status to keep, and a null `authStatus` renders the
    // LoginScreen exactly as a real sign-out would. Retry with backoff so a
    // slow boot (IPC still wiring up, cold network on the Cognito refresh)
    // resolves into the actual verdict instead of a spurious sign-in prompt.
    //
    // `authResolving` — NOT `loading` — is what keeps the App on the "checking
    // authentication" shell for the duration. `loading` cannot carry it: the
    // failsafe effect below forces `loading` false 3s after every transition
    // (deliberately, so a wedged IPC can't hang the app), which would leave the
    // LoginScreen showing for ~55 of the chain's ~67 worst-case seconds — a
    // LONGER spurious sign-out prompt than before the retries existed.
    // eslint-disable-next-line react-hooks/set-state-in-effect -- must be set before the first probe's await, or the App gate renders LoginScreen for a frame
    setAuthResolving(true);
    const firstProbeId = probeLedger.latestIssued + 1;
    const attempt = async (n: number) => {
      // A late reply or a pushed verdict can settle the chain between attempts.
      if (cancelled || hasNothingToResolve(firstProbeId)) return;
      const status = await checkAuthStatus();
      // A non-null result is a definitive verdict — including a legitimate
      // `authenticated:false` from an explicit sign-out. Only a thrown/timed-out
      // probe (null) is worth retrying.
      if (cancelled) return;
      if (status !== null || hasNothingToResolve(firstProbeId)) {
        setAuthResolving(false);
        return;
      }
      if (n + 1 >= AUTH_PROBE_MAX_ATTEMPTS) {
        log.warn(
          `Auth probe failed ${n + 1}x - giving up on the fast chain; ` +
            `showing the sign-in screen and re-probing every ${AUTH_PROBE_RECOVERY_INTERVAL_MS}ms`,
        );
        // Release the loading shell: from here the operator must be able to act
        // (the probe may be failing for a reason only they can fix). The
        // background recovery effect keeps trying so a merely slow network
        // resolves itself without them touching anything.
        setAuthResolving(false);
        return;
      }
      const delay = AUTH_PROBE_RETRY_BASE_MS * 2 ** n;
      log.warn(`Auth probe attempt ${n + 1} failed - retrying in ${delay}ms`);
      setLoading(true);
      retryTimer = setTimeout(() => void attempt(n + 1), delay);
    };
    void attempt(0);

    return () => {
      cancelled = true;
      if (retryTimer) clearTimeout(retryTimer);
      setAuthResolving(false);
    };
  }, [checkAuthStatus, hasNothingToResolve, isTier2, probeLedger, tierLoading]);

  /**
   * Background recovery for an UNRESOLVED first probe.
   *
   * `authStatus === null` after the bounded chain gave up means we never got a
   * verdict — the operator may well be signed in, but the App gate is showing
   * them `LoginScreen`. Nothing else re-probes: the 14-minute re-check below is
   * gated on `authStatus?.authenticated`, and `runner-tier-changed` only fires
   * on a user action. So keep probing slowly until a verdict lands.
   *
   * Deliberately NOT armed for a definitive `authenticated:false` — that is a
   * real sign-out, and re-probing it would be a pointless timer.
   */
  useEffect(() => {
    if (tierLoading || !isTier2) return;
    if (authStatus !== null) return;
    if (authResolving) return; // the fast chain owns the probe
    log.debug("Auth unresolved - arming slow background re-probe");
    const intervalId = setInterval(() => {
      log.debug("Slow auth re-probe firing");
      void checkAuthStatus();
    }, AUTH_PROBE_RECOVERY_INTERVAL_MS);
    return () => clearInterval(intervalId);
  }, [tierLoading, isTier2, authStatus, authResolving, checkAuthStatus]);

  /**
   * Re-check auth status when the runner tier changes underneath us.
   *
   * `useRunnerTier` already re-reads the tier on the `runner-tier-changed`
   * window event, but when the tier is ALREADY "qontinui_account" (e.g. a
   * prior sign-in promoted it, but the auth status was still unauthenticated
   * so `LoginScreen` was showing), a fresh sign-in does NOT change the `tier`
   * value — so the mount effect above (keyed on `isTier2`) never re-runs and
   * `authStatus.authenticated` stays stale-false. The App gate
   * (`isTier2 && !authenticated → LoginScreen`) then keeps showing the
   * sign-in screen until a process restart.
   *
   * Listening for the same event here and re-running `checkAuthStatus` flips
   * `authenticated` live so the view leaves `LoginScreen` without a restart.
   */
  useEffect(() => {
    const onTierChanged = () => {
      log.debug("runner-tier-changed observed - re-checking auth status");
      void checkAuthStatus();
    };
    window.addEventListener("runner-tier-changed", onTierChanged);
    return () => window.removeEventListener("runner-tier-changed", onTierChanged);
  }, [checkAuthStatus]);

  /**
   * Synthesize a local-guest authStatus for Tier 0/1 — but ONLY when the tier is
   * actually KNOWN to be local/local_provider.
   *
   * NO-DOWNGRADE: the guard here is the actual fix for the flagship symptom. If
   * the tier is UNKNOWN (settings.json unreadable), `isTier2` is false — but
   * fabricating a local-guest identity in that case is exactly the silent
   * downgrade this change removes: a real Tier-2 runner would render as a
   * local-guest shell with every cloud feature gone and no error shown. So we
   * require `tierKnown` before synthesizing, and bail on `tierUnknown`. In the
   * unknown state we hold `authStatus` at null; the App gate renders the
   * tier-unavailable screen, and this effect re-runs (its deps include
   * `tierKnown`/`tierUnknown`) to synthesize normally once the tier resolves —
   * e.g. settings.json becomes readable again and a re-read lands a real tier.
   */
  useEffect(() => {
    if (tierLoading) return;
    if (tierUnknown) return;
    if (tierKnown && !isTier2 && authStatus === null) {
      queueMicrotask(() => {
        setAuthStatus({
          authenticated: true,
          user: { id: "local-guest", email: "", name: null },
          device_info: null,
        });
        // Tier 0/1 never probes, so the probe is trivially resolved.
        setProbeUnresolved(false);
        setLoading(false);
      });
    }
  }, [tierLoading, tierUnknown, tierKnown, isTier2, authStatus]);

  /**
   * Failsafe timeout for loading state. If `loading` is still true after 3
   * seconds, force it to false so a wedged IPC channel can never hang the app
   * on "Loading..." forever. Re-arms on every `loading` transition.
   *
   * This intentionally does NOT know about the first-probe retry chain, and it
   * must not: the chain's own bound is `authResolving`, which the App gate
   * honours separately. Keeping the two apart is what lets the retry chain stay
   * in the loading SHELL (via `authResolving`) without weakening the guarantee
   * that a stuck `loading` flag always clears.
   */
  useEffect(() => {
    if (!loading) return;

    const timeout = setTimeout(() => {
      log.warn("Loading timeout - forcing loading to false");
      setLoading(false);
    }, 3000);

    return () => clearTimeout(timeout);
  }, [loading]);

  /**
   * Periodic auth-status re-check when authenticated (Tier 2 only).
   */
  useEffect(() => {
    // Tier 0/1 have no backend session to re-validate.
    if (!isTier2) return;
    log.debug("useEffect[auto-recheck] triggered", { authenticated: authStatus?.authenticated });

    if (!authStatus?.authenticated) {
      log.debug("useEffect[auto-recheck] - NOT authenticated, skipping timer setup");
      return;
    }

    log.debug("useEffect[auto-recheck] - IS authenticated, setting up status re-check timer");
    const intervalId = setInterval(() => {
      log.debug("Auth re-check timer fired - calling refreshAuth()");
      refreshAuth();
    }, AUTH_RECHECK_INTERVAL);

    return () => {
      log.debug("useEffect[auto-recheck] cleanup - clearing status re-check timer");
      clearInterval(intervalId);
    };
  }, [authStatus, refreshAuth, isTier2]);

  const contextValue: AuthContextValue = {
    authStatus,
    // The tier read is part of "still loading auth" — while `tierLoading` is
    // true we do not yet know which tier the runner is, so nothing downstream
    // (local-guest synthesis, the Tier-2 probe, the App gate) can decide yet.
    // Folding it in here keeps the App's loading shell up for the duration of a
    // (possibly retrying) tier read, so the app never flashes past it into a
    // wrong surface. The internal `loading` state still owns the 3s failsafe.
    loading: loading || tierLoading,
    authResolving,
    error,
    // Retained for API stability: dev email/password auto-login is removed, so
    // there is never a pending auto-login. Consumers (App, PromptHomePage) gate
    // on this; keeping it constant-false preserves their logic.
    devAutoLoginPending: false,
    // Tier 2 only: no definitive verdict yet. Consumers must NOT read this as
    // "signed out" — see `checkAuthStatus`.
    authProbeUnresolved: isTier2 && probeUnresolved,
    tier,
    // The third tier state. When true, the tier could NOT be determined
    // (settings.json unreadable, retries exhausted): consumers must neither
    // treat the runner as Tier 2 nor as local-guest — they must HOLD and surface
    // `tierError`. False while loading or once the tier is known.
    tierUnknown,
    tierError,
    logout,
    signOutFull,
    refreshAuth,
  };

  return <AuthContext.Provider value={contextValue}>{children}</AuthContext.Provider>;
}

/**
 * Hook to use auth context
 * Must be used within AuthProvider
 */
export function useAuth(): AuthContextValue {
  const context = useContext(AuthContext);
  if (!context) {
    throw new Error("useAuth must be used within AuthProvider");
  }
  return context;
}
