import type { ReactNode } from "react";
import type { RestoreFailure } from "./restoreBook";

interface EmptyTerminalPageProps {
  /** Why the page's last restore brought nothing back, when it failed. */
  failure?: RestoreFailure;
  /** The page's restore has ended. Until then nobody knows whether the page is empty. */
  restored: boolean;
  /** Sessions of the page wait: coord's drain or dispatch role withholds their restore. */
  waiting: boolean;
}

function Key({ children }: { children: ReactNode }) {
  return (
    <kbd className="px-1.5 py-0.5 rounded bg-[#2a2d3d] text-[#a9b1d6] text-xs font-mono">
      {children}
    </kbd>
  );
}

function text({ failure, restored, waiting }: EmptyTerminalPageProps): ReactNode {
  switch (failure?.what) {
    case "terminals-unlisted":
      return "Your running sessions could not be listed. This does not stop them. Trying again...";
    case "sessions-unread":
      return "Your saved sessions could not be read. Trying again...";
    case "restore-failed":
      return (
        <>
          The sessions of this page could not be restored. To start a new one, press{" "}
          <Key>Ctrl+Shift+T</Key> or click +.
        </>
      );
  }
  if (waiting) {
    return (
      <>
        Saved session tabs are not restored for now — they wait, nothing is lost. To open a
        terminal, press <Key>Ctrl+Shift+T</Key> or click +.
      </>
    );
  }
  if (!restored) return "Loading terminals...";
  return (
    <>
      No terminals open. Press <Key>Ctrl+Shift+T</Key> or click + to create one.
    </>
  );
}

/** What a terminal page without panes says. The technical cause is the tooltip. */
export function EmptyTerminalPage(props: EmptyTerminalPageProps) {
  return (
    <div className="h-full flex flex-col items-center justify-center text-[#565f89] gap-2">
      <span
        role="status"
        className="text-sm px-4 text-center"
        title={props.failure?.cause}
        data-ui-bridge-id="terminal-page-empty"
        data-restore-failure={props.failure?.what}
      >
        {text(props)}
      </span>
    </div>
  );
}
