import { createContext, useContext } from "react";
import {
  ColdResumeGuard,
  RerunTimers,
  RestoreRerunQueue,
  type NeedsAccountRecord,
  type RestoreRerunWiring,
} from "./useTerminalInitialization";

/** Why a page's restore brought nothing back. */
export interface RestoreFailure {
  /**
   * - `terminals-unlisted`: the running terminals could not be listed. It is tried again.
   * - `sessions-unread`: the saved sessions could not be read. It is tried again.
   * - `restore-failed`: anything else. It is not.
   */
  what: "terminals-unlisted" | "sessions-unread" | "restore-failed";
  /** The technical error. */
  cause: string;
}

/** What the page shows of the book. A new object whenever something in it changed. */
export interface RestoreView {
  /** Grows when a page's claim was given back: the page on screen then restores again. */
  epoch: number;
  completePages: ReadonlySet<string>;
  deferredPages: ReadonlySet<string>;
  waitingPages: ReadonlySet<string>;
  needsAccount: NeedsAccountRecord[];
  /** The pages whose last restore failed. A page stays in here while it is tried again. */
  failures: ReadonlyMap<string, RestoreFailure>;
}

/**
 * What a window knows of its pages' restores: which page was restored, which one waits,
 * which run is the newest. It lives beside the pages' scopes and not in the page component,
 * because opening a new page mounts that component again. A record that went with it
 * restored every older page a second time.
 *
 * Runs go on while no page component is mounted; the next one finds here what they did.
 */
export class RestoreBook {
  /** The pages whose restore was begun, each with the scope it was begun for. See `claimInitForPage`. */
  readonly claims = new Map<string, unknown>();
  /**
   * The page scope each page's newest run was claimed for. Unlike `claims`, a release
   * (drain lift, re-activation, re-run trigger) never deletes it, so it always names the
   * LIVE scope: a run whose scope is no longer this one is stale (its scope unmounted and
   * the page id was re-minted) and must not touch the page's restore state.
   */
  readonly liveScopes = new Map<string, unknown>();
  /**
   * Pages whose restore has fully drained; their auto-save gate is open. A page whose
   * restore the drain deferred is in here too.
   */
  readonly completePages = new Set<string>();
  /**
   * Pages whose restore the drain deferred, so their re-run merges into the tabs that
   * exist by then instead of re-laying the page out.
   */
  readonly drainDeferredPages = new Set<string>();
  /** The deferred pages of which the registry has sessions to bring back. */
  readonly recordsWait = new Set<string>();
  /**
   * Pages whose last run was deferred by the drain: the ones whose claim the lift
   * releases. Their next run does not close the trim hold until it knows it is not
   * deferred again.
   */
  readonly deferredRetryPages = new Set<string>();
  /**
   * Each page's newest restore run. A re-run can start before an earlier run's drain
   * timer fires, and that timer must not release the hold the newer run still needs.
   */
  readonly newestRun = new Map<string, number>();
  /** Sessions a run is creating a tab for right now. */
  readonly coldResumes = new ColdResumeGuard();
  /**
   * Released sessions whose relaunch is scheduled, each with the dead pane it replaces.
   * The re-run closes the pane once the replacement tab exists, or banners it when it
   * declines.
   */
  readonly deadPaneFor = new Map<string, string>();
  /** The re-run queue, an aborted restore's backoff retries, and how they ask again. */
  readonly rerun: RestoreRerunWiring = {
    queue: new RestoreRerunQueue(),
    timers: new RerunTimers(),
    markMerging: (pageId) => this.drainDeferredPages.add(pageId),
    // `merge`: into the page's live tabs, like a drain re-run. Otherwise it retries an
    // aborted first restore, as that restore.
    trigger: (pageId, merge) => {
      if (merge) this.drainDeferredPages.add(pageId);
      this.claims.delete(pageId);
      this.change({ epoch: this.view.epoch + 1 });
    },
  };

  private orphansClaimed = false;
  private allowed = 0;
  private readonly listeners = new Set<() => void>();
  private view: RestoreView = {
    epoch: 0,
    completePages: new Set(),
    deferredPages: new Set(),
    waitingPages: new Set(),
    needsAccount: [],
    failures: new Map(),
  };

  readonly subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  };
  readonly getView = (): RestoreView => this.view;

  /**
   * Orphan records are adopted by ONE page, the first to restore: two would each restore
   * the same orphan. True for the caller that may. See `recordBelongsToRestore`.
   */
  claimOrphans(): boolean {
    if (this.orphansClaimed) return false;
    this.orphansClaimed = true;
    return true;
  }
  /** The run that claimed them has read nothing. */
  releaseOrphans(): void {
    this.orphansClaimed = false;
  }

  /**
   * How many snapshots have allowed autonomous spawns: a run compares it to see whether
   * one came while it was asking.
   */
  get allowedSnapshots(): number {
    return this.allowed;
  }
  /**
   * A snapshot allows autonomous spawns: the deferred pages restore again, the one on
   * screen now and each other one when it is selected. A page leaves `deferredRetryPages`
   * when its next run begins and its claim is released only once, so each deferral leads
   * to one re-run, however many snapshots follow.
   */
  noteSpawnsAllowed(): void {
    this.allowed++;
    let released = false;
    for (const page of this.deferredRetryPages) released = this.claims.delete(page) || released;
    if (released) this.change({ epoch: this.view.epoch + 1 });
  }

  /**
   * Show which pages are complete and which are deferred. The "Since restart" strip speaks
   * only once every page with an earlier session has settled, which is this and never the
   * boot census: that runs before any restore.
   */
  publishPages(): void {
    this.change({
      completePages: new Set(this.completePages),
      deferredPages: new Set(this.drainDeferredPages),
      waitingPages: new Set(this.recordsWait),
    });
  }

  /** How the newest restore of `pageId` ended: `null` when it did not fail. */
  noteFailure(pageId: string, failure: RestoreFailure | null): void {
    if (!failure && !this.view.failures.has(pageId)) return;
    const failures = new Map(this.view.failures);
    if (failure) failures.set(pageId, failure);
    else failures.delete(pageId);
    this.change({ failures });
  }

  readonly setNeedsAccount = (
    update: (prev: NeedsAccountRecord[]) => NeedsAccountRecord[],
  ): void => {
    this.change({ needsAccount: update(this.view.needsAccount) });
  };

  private change(part: Partial<RestoreView>): void {
    this.view = { ...this.view, ...part };
    for (const listener of this.listeners) listener();
  }
}

export const RestoreBookContext = createContext<RestoreBook | null>(null);

/** The window's {@link RestoreBook}. */
export function useRestoreBook(): RestoreBook {
  const book = useContext(RestoreBookContext);
  if (!book) throw new Error("useRestoreBook must be used within a TerminalSessionProvider");
  return book;
}
