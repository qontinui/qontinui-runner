/**
 * Why a terminal could not be started, in the runner's own words. Nothing else
 * says it: the tab that would carry the message does not exist.
 *
 * It stays until it is dismissed. A restart that restores many tabs can refuse
 * several at once, and a toast would be gone before they are read.
 */

import { useUIElement } from "@qontinui/ui-bridge";

interface StartFailureNoticeProps {
  /** One sentence per distinct failure, oldest first. */
  failures: readonly string[];
  onDismiss: () => void;
}

export function StartFailureNotice({ failures, onDismiss }: StartFailureNoticeProps) {
  const { ref } = useUIElement({
    id: "terminal-start-failure-notice",
    type: "generic",
    label: "Terminal start failure notice",
  });

  return (
    <div
      ref={ref}
      role="alert"
      data-testid="start-failure-notice"
      className="flex items-start gap-2 px-3 py-1.5 bg-[#f7768e]/15 border-b border-[#f7768e]/40 shrink-0"
    >
      <span className="text-[10px] uppercase tracking-wider text-[#f7768e] shrink-0 mt-px">
        Terminal not started
      </span>
      <ul className="text-[10px] leading-snug text-[#c0caf5] flex-1 max-h-24 overflow-y-auto break-words">
        {failures.map((failure) => (
          <li key={failure}>{failure}</li>
        ))}
      </ul>
      <button
        type="button"
        data-testid="start-failure-notice-dismiss"
        aria-label="Dismiss terminal start failure notice"
        onClick={onDismiss}
        className="text-[#f7768e] hover:text-[#c0caf5] leading-none px-1 shrink-0"
      >
        ×
      </button>
    </div>
  );
}
