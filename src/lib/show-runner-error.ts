/** Open Settings, Runner Errors, also at one error. */

const SHOW = "runner-errors:show";
let wanted: string | null = null;

export function showRunnerErrors(): void {
  window.dispatchEvent(
    new CustomEvent("ui-bridge-set-tab", { detail: { tab: "settings-runner-errors" } }),
  );
}

export function showRunnerError(sig: string): void {
  wanted = sig;
  showRunnerErrors();
  window.dispatchEvent(new Event(SHOW));
}

/** The error the page was opened for; asked once, it is forgotten. */
export function takeWantedRunnerError(): string | null {
  const sig = wanted;
  wanted = null;
  return sig;
}

/** For a page that is open already. */
export function onShowRunnerError(show: () => void): () => void {
  window.addEventListener(SHOW, show);
  return () => window.removeEventListener(SHOW, show);
}
