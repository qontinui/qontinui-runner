/**
 * Ordering for auth-status probes whose answers can arrive late, twice, or on
 * two channels.
 *
 * `AuthProvider` stops WAITING for a `check_auth_status` reply after a timeout,
 * but the reply is still a true answer when it lands. Discarding it left a
 * signed-in runner on "Checking authentication…" indefinitely: whenever replies
 * took longer than the timeout, every probe was answered and every answer was
 * thrown away. The backend also pushes its verdict as an event
 * ({@link AUTH_STATUS_VERDICT_EVENT}), so one probe can be answered twice.
 *
 * The rule is by ISSUE order, not arrival order: an answer is accepted unless a
 * later-issued one has already settled the state. A sign-out takes an id too,
 * when it is REQUESTED, so it outranks earlier probes but not a later sign-in.
 */

/**
 * Pushed by the Rust `check_auth_status` command to the asking webview as soon
 * as the verdict is known, before the profile lookup. Must match
 * `AUTH_STATUS_VERDICT_EVENT` in `src-tauri/src/commands/auth.rs`.
 */
export const AUTH_STATUS_VERDICT_EVENT = "auth-status-verdict";

export class AuthProbeLedger {
  // Verdict events reach every window, and every page counts its probes from 1,
  // so a bare number could be mistaken for this page's own after a reload or
  // from a pop-out terminal window.
  private readonly pageId = crypto.randomUUID();
  private issued = 0;
  private settled = 0;

  /** Register a new probe and return its id (ids start at 1). */
  issue(): number {
    this.issued += 1;
    return this.issued;
  }

  /** The form of `probeId` sent to the backend, unique to this page load. */
  tokenFor(probeId: number): string {
    return `${this.pageId}:${probeId}`;
  }

  /** The probe id in `token`, or null when another page load issued it. */
  idFromToken(token: string): number | null {
    const prefix = `${this.pageId}:`;
    return token.startsWith(prefix) ? Number(token.slice(prefix.length)) : null;
  }

  /** The newest probe id issued so far; 0 before the first. */
  get latestIssued(): number {
    return this.issued;
  }

  /**
   * Accept an answer to `probeId`. Returns false when it is superseded, and
   * the caller must then leave the auth state alone. The same probe may be
   * accepted twice: the event carries the verdict, the reply adds the profile.
   */
  accept(probeId: number): boolean {
    if (probeId < this.settled) return false;
    this.settled = probeId;
    return true;
  }

  /** Has `probeId`, or anything issued after it, been answered? */
  isSettled(probeId: number): boolean {
    return this.settled >= probeId;
  }
}
