import { ProjectPageStart } from "./ProjectPageStart";

interface EmptyTerminalPageProps {
  pages: readonly { id: string; defaultWorkingDir?: string }[] | undefined;
  pageId: string;
  /** Both resolve to the ids of the terminals that were started. */
  onOpenTerminal: () => Promise<readonly string[]>;
  onStartClaude: () => Promise<readonly string[]>;
}

/** A page without terminals: a project's page offers to start in its folder. */
export function EmptyTerminalPage({
  pages,
  pageId,
  onOpenTerminal,
  onStartClaude,
}: EmptyTerminalPageProps) {
  // Set on a project's page: new terminals there open in the project's folder.
  const folder = pages?.find((p) => p.id === pageId)?.defaultWorkingDir;
  if (folder) {
    return (
      <ProjectPageStart
        // A failure belongs to the page it happened on.
        key={pageId}
        folder={folder}
        onOpenTerminal={onOpenTerminal}
        onStartClaude={onStartClaude}
      />
    );
  }
  return (
    <div className="h-full flex flex-col items-center justify-center text-[#565f89] gap-2">
      <span className="text-sm">
        No terminals open. Press{" "}
        <kbd className="px-1.5 py-0.5 rounded bg-[#2a2d3d] text-[#a9b1d6] text-xs font-mono">
          Ctrl+Shift+T
        </kbd>{" "}
        or click + to create one.
      </span>
    </div>
  );
}
