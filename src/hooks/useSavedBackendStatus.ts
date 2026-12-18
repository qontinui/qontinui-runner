/**
 * The saved-backend status read, shared by two kinds of consumer:
 *
 *   - The two OPERATOR sign-in surfaces (the in-app WebIntegrationAuthBanner
 *     and Settings → Account) DECIDE their sign-in target from it — one copy
 *     of the read, the `web-integration-changed` listener, the issue-order
 *     guard and Retry, which each surface used to carry on its own.
 *   - The two GATE screens (LoginScreen and the setup wizard's GithubRepoPicker,
 *     whose `SignInButton` renders the line) are DISPLAY-ONLY consumers: they
 *     read `decisionStatus` to name a BOUNDED sign-in target
 *     (`SignInTargetLine`), use neither `retry` nor `reading`, and call
 *     `refresh()` when one of their sign-ins settles, or a held sign-in is
 *     dropped without running (`useRefreshOnSettle`): `finalize_signed_in`
 *     does emit `web-integration-changed` after rewriting the saved backend
 *     URL, but the settle re-read makes the status current by the time the
 *     sign-in settles rather than whenever the event lands, and a dropped
 *     hold's own reads found the status unbounded. Their clicks decide the target afresh
 *     through `resolveSignInDecision("gate")`, never from this hook.
 *
 * Returned fields (two stale-status readings, named, never a mode flag):
 *   - `lastStatus` — the last SUCCESSFUL read. A failed re-read keeps it. The
 *     banner reads it for visibility, so a failed re-read neither hides nor
 *     flashes the banner.
 *   - `phase` — `loading` (the first read has not settled and nothing has
 *     failed), `unknown` (the latest read failed, or answered with a
 *     `settingsFault` — the decision's re-readable arms), `known` otherwise.
 *   - `decisionStatus` — the status the sign-in target is decided from:
 *     `lastStatus` when `phase === "known"`, else `null`. Account displays it;
 *     both OPERATOR surfaces take their target from it; the gate screens only
 *     display a bounded target drawn from it.
 *   - `reading` — true from a Retry until the LATEST-ISSUED read settles,
 *     whichever trigger issued it: a `web-integration-changed` read issued
 *     after the Retry supersedes the Retry's read, and "Reading…" stays up
 *     until that later read settles.
 *   - `retry()` — re-read the status; a no-op while `loading` or `reading`.
 *   - `refresh()` — re-read the status, UNGATED and without setting `reading`:
 *     the read is issued even while `loading` (it supersedes a still-pending
 *     first read under the issue-order guard). For a consumer that knows the
 *     saved status just changed — a gate screen whose sign-in settled. A no-op
 *     only once unmounted.
 *   - `refreshing` — true from a `refresh()` until the LATEST-ISSUED read
 *     settles (ok or failed): while it is true, `lastStatus` predates the
 *     change the caller knows of, so a gate screen shows no target. A read
 *     issued after the refresh supersedes it and clears the flag when IT
 *     settles, so a superseded refresh never leaves it stuck; nothing sets
 *     state after unmount.
 *
 * A status missing the runner's verdict fields is `known` here: the operator
 * surfaces name that doubt beside the effective target before the click
 * (`signInTargetExplanation`), because a re-read cannot fix build skew.
 */

import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

import {
  isRereadableArm,
  signInDecisionFrom,
  type SavedBackendStatus,
} from "@/lib/savedBackendUrl";

export type SavedBackendPhase = "loading" | "known" | "unknown";

/** What an operator surface's sign-in control does right now. */
export type SignInControl = "wait" | "retry" | "reading" | "sign-in";

/**
 * The sign-in control for an operator surface. Both surfaces' handlers branch
 * on this FIRST, and their renders derive the label from it, so the guard and
 * the label cannot disagree.
 *
 *   - `busy` (a sign-in is in flight) wins: `wait` — never Retry beside it.
 *   - `reading` (a Retry's re-read is pending): `reading` — "Reading…", no-op.
 *   - `loading`: `wait` — disabled under the normal label.
 *   - `unknown`: `retry` — re-read instead of guessing a target.
 *   - `known`: `sign-in`.
 */
export function signInControl(
  phase: SavedBackendPhase,
  reading: boolean,
  busy: boolean,
): SignInControl {
  if (busy) return "wait";
  if (reading) return "reading";
  if (phase === "loading") return "wait";
  if (phase === "unknown") return "retry";
  return "sign-in";
}

export interface SavedBackendStatusState<T extends SavedBackendStatus> {
  lastStatus: T | null;
  phase: SavedBackendPhase;
  decisionStatus: T | null;
  reading: boolean;
  retry: () => void;
  refresh: () => void;
  refreshing: boolean;
}

export function useSavedBackendStatus<T extends SavedBackendStatus = SavedBackendStatus>({
  onReadError,
}: {
  /** Called with the error when the LATEST-issued read fails. */
  onReadError?: (err: unknown) => void;
} = {}): SavedBackendStatusState<T> {
  const [lastStatus, setLastStatus] = useState<T | null>(null);
  const [latestFailed, setLatestFailed] = useState(false);
  // Set by `retry()`; cleared only when the latest-issued read settles, so
  // `reading` is exactly "a Retry was made and the latest-issued read has not
  // settled" — a superseding read keeps it set until THAT read settles.
  const [retryArmed, setRetryArmed] = useState(false);
  // Set by `refresh()`; cleared, like `retryArmed`, only when the
  // latest-issued read settles.
  const [refreshArmed, setRefreshArmed] = useState(false);
  // Issue order of reads (mount + each `web-integration-changed` + Retry +
  // `refresh()`). Reads
  // overlap and may settle out of order; only the latest-issued may set state.
  const issuedSeq = useRef(0);
  // The live effect run's read, so `retry()` can issue one under the same
  // `cancelled` + issue-order guards; null once unmounted.
  const issueReadRef = useRef<(() => void) | null>(null);
  const onReadErrorRef = useRef(onReadError);
  useEffect(() => {
    onReadErrorRef.current = onReadError;
  }, [onReadError]);

  useEffect(() => {
    let cancelled = false;
    const issueRead = () => {
      // A superseded effect run's listener must not bump the counter and drop
      // the live run's read.
      if (cancelled) return;
      const seq = ++issuedSeq.current;
      const isLatest = () => !cancelled && seq === issuedSeq.current;
      invoke<T>("get_web_integration_status").then(
        (next) => {
          if (!isLatest()) return;
          setLastStatus(next);
          setLatestFailed(false);
          setRetryArmed(false);
          setRefreshArmed(false);
        },
        (err: unknown) => {
          if (!isLatest()) return;
          setLatestFailed(true);
          setRetryArmed(false);
          setRefreshArmed(false);
          onReadErrorRef.current?.(err);
        },
      );
    };
    issueReadRef.current = issueRead;
    issueRead();
    const unlisten = listen("web-integration-changed", () => issueRead());
    return () => {
      cancelled = true;
      if (issueReadRef.current === issueRead) issueReadRef.current = null;
      unlisten
        .then((fn) => fn())
        .catch(() => {
          /* listener cleanup is best-effort */
        });
    };
  }, []);

  let phase: SavedBackendPhase;
  if (latestFailed) phase = "unknown";
  else if (lastStatus === null) phase = "loading";
  else
    phase = isRereadableArm(signInDecisionFrom(lastStatus, "operator").arm) ? "unknown" : "known";

  const reading = retryArmed;

  const retry = useCallback(() => {
    if (phase === "loading" || reading) return;
    const issueRead = issueReadRef.current;
    if (!issueRead) return;
    setRetryArmed(true);
    issueRead();
  }, [phase, reading]);

  const refresh = useCallback(() => {
    const issueRead = issueReadRef.current;
    if (!issueRead) return;
    setRefreshArmed(true);
    issueRead();
  }, []);

  return {
    lastStatus,
    phase,
    decisionStatus: phase === "known" ? lastStatus : null,
    reading,
    retry,
    refresh,
    refreshing: refreshArmed,
  };
}

/**
 * Call `refresh` on a gate screen when the status it last read may no longer
 * hold. `busy` is the screen's sign-in-in-flight flag; `held` is whether a
 * fallback hold exists. Two edges fire, each once:
 *
 *   - SETTLE — `busy` goes true → false with no hold. Why: `finalize_signed_in`
 *     rewrites `web_integration.backend_url` to the URL it signed in against,
 *     so the status read before the sign-in is stale once it settles; the
 *     event it emits afterwards may land after the settle, so the re-read is
 *     issued at the settle itself. A withheld click also drops `busy`,
 *     but sets the hold in the same update, so it fires nothing — no sign-in
 *     ran.
 *   - RELEASE — `held` goes true → false while idle before AND after (the
 *     hold was dropped without a run, e.g. an edit of the held credentials).
 *     Why: the click's own reads just found the status unbounded, so the
 *     status read before the click is not to be trusted. A hold released by
 *     STARTING a run (Retry or production) sets `busy` in the same update, so
 *     it fires nothing here; that run fires SETTLE once it ends.
 *
 * Never fires on mount: the previous values start at the mount-time ones. A
 * layout effect, so the re-read (and the hook's `refreshing`) is under way
 * before the frame is painted.
 */
export function useRefreshOnSettle(busy: boolean, held: boolean, refresh: () => void): void {
  const previous = useRef({ busy, held });
  useLayoutEffect(() => {
    const was = previous.current;
    const settled = was.busy && !busy && !held;
    const released = was.held && !held && !was.busy && !busy;
    if (settled || released) refresh();
    previous.current = { busy, held };
  }, [busy, held, refresh]);
}
