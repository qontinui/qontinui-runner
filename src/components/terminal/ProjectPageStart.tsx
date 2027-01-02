import { useState } from "react";
import { Bot, TerminalSquare } from "lucide-react";

import { describeThrown } from "@/lib/utils";

interface ProjectPageStartProps {
  /** The folder both buttons start in: the page's own default. */
  folder: string;
  /** Both resolve to the ids of the terminals that were started. */
  onOpenTerminal: () => Promise<readonly string[]>;
  onStartClaude: () => Promise<readonly string[]>;
}

const BUTTON_CLASS =
  "flex items-center gap-2 px-3 py-1.5 rounded-md text-sm font-medium border border-[#2a2d3d] " +
  "text-[#c0caf5] hover:bg-[#2a2d3d] disabled:opacity-50 transition-colors " +
  "outline-hidden focus-visible:ring-2 focus-visible:ring-[#7aa2f7]";

const OPEN_TERMINAL_ID = "terminal.project-open-terminal";

/** Put the keyboard on the first button, when `page` shows this. */
export function focusProjectPageStart(page: HTMLElement | null): void {
  page?.querySelector<HTMLElement>(`[data-ui-bridge-id="${OPEN_TERMINAL_ID}"]`)?.focus();
}

/** What a project's terminal page shows while it holds no terminal. */
export function ProjectPageStart({ folder, onOpenTerminal, onStartClaude }: ProjectPageStartProps) {
  const [starting, setStarting] = useState(false);
  const [failure, setFailure] = useState<string | null>(null);

  // The page replaces this as soon as a terminal is there; until then a second
  // click would start a second one.
  const start = async (run: () => Promise<readonly string[]>) => {
    setStarting(true);
    setFailure(null);
    try {
      const started = await run();
      // Why is not known here: the person may have declined the launch.
      if (started.length === 0) setFailure("Nothing was started.");
    } catch (err) {
      setFailure(`Nothing was started: ${describeThrown(err, "unknown error")}`);
    } finally {
      setStarting(false);
    }
  };

  return (
    <div className="h-full flex flex-col items-center justify-center text-[#565f89] gap-4 px-6">
      <div className="max-w-full text-center">
        <p className="text-sm">No terminals open in this project.</p>
        <p className="text-xs font-mono text-[#a9b1d6] truncate mt-1" title={folder}>
          {folder}
        </p>
      </div>
      <div className="flex items-center gap-2">
        <button
          type="button"
          data-ui-bridge-id={OPEN_TERMINAL_ID}
          disabled={starting}
          onClick={() => void start(onOpenTerminal)}
          className={BUTTON_CLASS}
        >
          <TerminalSquare className="w-4 h-4" aria-hidden="true" />
          Open a terminal here
        </button>
        <button
          type="button"
          data-ui-bridge-id="terminal.project-start-claude"
          disabled={starting}
          onClick={() => void start(onStartClaude)}
          className={BUTTON_CLASS}
        >
          <Bot className="w-4 h-4" aria-hidden="true" />
          Start Claude here
        </button>
      </div>
      {failure && (
        <p role="alert" className="max-w-full text-sm text-[#f7768e] text-center break-words">
          {failure}
        </p>
      )}
    </div>
  );
}
