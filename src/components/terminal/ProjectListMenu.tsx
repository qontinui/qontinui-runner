/**
 * The saved projects, behind the small arrow beside "+" in the terminal page
 * tabs: open one in its terminal page, add a folder, or take one off the list.
 *
 * The menu is rendered in a portal, so the tab strip cannot clip it.
 */

import { useEffect, useRef, useState } from "react";
import * as Dialog from "@radix-ui/react-dialog";
import * as DropdownMenu from "@radix-ui/react-dropdown-menu";
import { open as pickFolder } from "@tauri-apps/plugin-dialog";
import { useUIComponent } from "@qontinui/ui-bridge";
import { ChevronDown, Folder, FolderPlus, RefreshCw, X } from "lucide-react";

import { MENU_CONTENT_CLASS, MENU_ITEM_CLASS } from "@/components/ui/menuStyles";
import { readSavedProjects, useSavedProjects, type SavedProject } from "@/hooks/useSavedProjects";
import { guardedHandler } from "@/lib/ui-bridge/guardedHandler";
import { describeThrown } from "@/lib/utils";
import { gestureSource, type TabChangeSource } from "@/components/navigation";
import { activateSavedProject } from "./activeProject";
import { addProjectFolder, folderName } from "./addProjectFolder";
import { textArg } from "./commands";

/** The component id the list's actions register under. */
export const PROJECT_LIST_COMPONENT_ID = "terminal-projects";

const PROJECT_ID_SCHEMA = { projectId: "string" } as const;
const ADD_FOLDER_SCHEMA = { path: "string (optional)" } as const;

/** How long a note that reports no problem stays. */
const NOTE_MS = 6000;

interface Note {
  text: string;
  failed?: boolean;
}

/** The saved project with this id, from a fresh read: the caller may just have added it. */
async function savedProjectById(id: string): Promise<SavedProject> {
  const project = (await readSavedProjects()).find((p) => p.id === id);
  if (!project) throw new Error(`no saved project with id "${id}"`);
  return project;
}

export interface ProjectListMenuProps {
  /**
   * Show the Terminal, where the project's page now is. An agent can open a
   * project too, also from another page; only the operator gets the keyboard
   * put into it.
   */
  onShowTerminal: (source: TabChangeSource) => void;
}

export function ProjectListMenu({ onShowTerminal }: ProjectListMenuProps) {
  const { projects, loading, error, refresh, removeProject } = useSavedProjects();
  const arrowRef = useRef<HTMLButtonElement>(null);
  const [note, setNote] = useState<Note | null>(null);

  // The menu is closing because a project was opened from it.
  const openedRef = useRef(false);

  // The project the person asked to remove. The question opens once the menu has
  // closed, so that the two never hold the keyboard focus at the same time.
  const askNextRef = useRef<SavedProject | null>(null);
  const [asking, setAsking] = useState<SavedProject | null>(null);
  const [removing, setRemoving] = useState(false);
  const [removeError, setRemoveError] = useState<string | null>(null);

  useEffect(() => {
    if (!note || note.failed) return;
    const timer = setTimeout(() => setNote(null), NOTE_MS);
    return () => clearTimeout(timer);
  }, [note]);

  const openProject = (project: SavedProject, source: TabChangeSource) => {
    activateSavedProject(project);
    onShowTerminal(source);
  };

  /**
   * A row was picked. The project is read again: it can have been removed or
   * bound to a page, in another window, since the list was read.
   */
  const openRow = async ({ id, name }: SavedProject) => {
    const source = gestureSource();
    try {
      const project = (await readSavedProjects()).find((p) => p.id === id);
      if (project) return openProject(project, source);
      setNote({ text: `“${name}” is no longer in the list.`, failed: true });
    } catch (err) {
      const why = describeThrown(err, "unknown error");
      setNote({ text: `“${name}” could not be opened: ${why}`, failed: true });
    }
    if (source === "operator") arrowRef.current?.focus();
  };

  const addFolder = async (path: string, source: TabChangeSource) => {
    const { project, alreadyListed } = await addProjectFolder(path);
    openProject(project, source);
    setNote(alreadyListed ? { text: `“${project.name}” was already in the list.` } : null);
    void refresh();
    return { projectId: project.id, alreadyListed };
  };

  const chooseFolder = async () => {
    setNote(null);
    let path: string | null;
    try {
      path = await pickFolder({ directory: true, multiple: false });
    } catch (err) {
      const why = describeThrown(err, "unknown error");
      setNote({ text: `The folder picker could not be opened: ${why}`, failed: true });
      return;
    }
    if (!path) return;
    try {
      // Whoever opened the picker, a person chose the folder in it.
      await addFolder(path, "operator");
    } catch (err) {
      const why = describeThrown(err, "unknown error");
      setNote({ text: `“${folderName(path)}” was not added: ${why}`, failed: true });
    }
  };

  const confirmRemove = async () => {
    if (!asking || removing) return;
    setRemoving(true);
    setRemoveError(null);
    try {
      await removeProject(asking.id);
      setAsking(null);
    } catch (err) {
      setRemoveError(describeThrown(err, "unknown error"));
    } finally {
      setRemoving(false);
    }
  };

  useUIComponent({
    id: PROJECT_LIST_COMPONENT_ID,
    name: "Saved projects",
    description:
      "The saved-project list behind the arrow beside '+' in the terminal page tabs. Project " +
      "ids are the `id` values of `list_saved_projects`.",
    actions: [
      {
        id: "open",
        label: "Open Project",
        description:
          "Show the Terminal on the project's page, making the page when it has none. Opens no terminal.",
        paramSchema: PROJECT_ID_SCHEMA,
        // `write` — stores the active project and may add a terminal page, which
        // can be closed again. No process starts.
        effect: "write",
        handler: guardedHandler("open", PROJECT_ID_SCHEMA, async (args) => {
          const project = await savedProjectById(textArg(args, "projectId"));
          openProject(project, "automation");
          return { projectId: project.id, path: project.path };
        }),
      },
      {
        id: "remove",
        label: "Remove Project",
        description:
          "Take the project off the list, without the question the on-screen button asks. The " +
          "folder is not deleted and open terminals keep running.",
        paramSchema: PROJECT_ID_SCHEMA,
        // `destructive` — adding the folder again makes a new record: what the
        // old one held besides the path (description, notes, processes) is gone.
        effect: "destructive",
        handler: guardedHandler("remove", PROJECT_ID_SCHEMA, async (args) => {
          const project = await savedProjectById(textArg(args, "projectId"));
          await removeProject(project.id);
          return { projectId: project.id };
        }),
      },
      {
        id: "add-folder",
        label: "Add a Folder",
        description:
          "Save exactly the folder `path` as a project and open it. Without `path`, opens the " +
          "native folder picker on the runner's screen and returns at once.",
        paramSchema: ADD_FOLDER_SCHEMA,
        // `write` — adds one record, which `remove` takes off again.
        effect: "write",
        handler: guardedHandler("add-folder", ADD_FOLDER_SCHEMA, async (args) => {
          const path = textArg(args, "path");
          if (path) return addFolder(path, "automation");
          void chooseFolder();
          return { picker: "opened" };
        }),
      },
    ],
  });

  const state = error
    ? `Your projects could not be read: ${error}`
    : projects.length > 0
      ? null
      : loading
        ? "Reading your projects…"
        : "No projects yet. Add a folder to open it here.";

  return (
    <>
      <DropdownMenu.Root
        onOpenChange={(isOpen) => {
          if (!isOpen) return;
          setNote(null);
          void refresh();
        }}
      >
        <DropdownMenu.Trigger asChild>
          <button
            ref={arrowRef}
            type="button"
            data-ui-bridge-id="terminal.projects"
            data-ui-bridge-persist="true"
            aria-label="Open a project"
            title="Open a project"
            className="flex items-center px-0.5 py-1 rounded text-[#565f89] hover:text-[#9ece6a] hover:bg-[#9ece6a]/10 transition-colors outline-hidden focus-visible:ring-2 focus-visible:ring-[#7aa2f7]"
          >
            <ChevronDown className="w-3 h-3" aria-hidden="true" />
          </button>
        </DropdownMenu.Trigger>
        <DropdownMenu.Portal>
          <DropdownMenu.Content
            align="start"
            sideOffset={5}
            collisionPadding={8}
            data-ui-bridge-id="terminal.projects-menu"
            aria-describedby={state ? "terminal-projects-state" : undefined}
            className={`${MENU_CONTENT_CLASS} w-[360px]`}
            onCloseAutoFocus={(e) => {
              if (openedRef.current) {
                // The keyboard goes to the project's page, not back to the arrow.
                openedRef.current = false;
                e.preventDefault();
                return;
              }
              const next = askNextRef.current;
              if (!next) return;
              askNextRef.current = null;
              e.preventDefault();
              setRemoveError(null);
              setAsking(next);
            }}
          >
            {state && (
              <div
                id="terminal-projects-state"
                role="status"
                className={`px-3 py-2 text-sm break-words ${error ? "text-destructive" : "text-muted-foreground"}`}
              >
                {state}
              </div>
            )}
            {error && (
              <DropdownMenu.Item
                data-ui-bridge-id="terminal.projects-retry"
                onSelect={(e) => {
                  e.preventDefault();
                  void refresh();
                }}
                className={MENU_ITEM_CLASS}
              >
                <RefreshCw className="w-4 h-4 shrink-0" aria-hidden="true" />
                Try again
              </DropdownMenu.Item>
            )}
            {projects.map((project) => (
              <DropdownMenu.Group
                key={project.id}
                aria-label={project.name}
                className="flex items-stretch"
              >
                <DropdownMenu.Item
                  data-ui-bridge-id={`terminal.project-open-${project.id}`}
                  textValue={project.name}
                  title={project.path}
                  onSelect={() => {
                    openedRef.current = true;
                    void openRow(project);
                  }}
                  className={`${MENU_ITEM_CLASS} flex-1 min-w-0`}
                >
                  <Folder className="w-4 h-4 shrink-0" aria-hidden="true" />
                  <span className="min-w-0">
                    <span className="block truncate">{project.name}</span>
                    <span className="block truncate text-xs text-muted-foreground">
                      {project.path}
                    </span>
                  </span>
                </DropdownMenu.Item>
                <DropdownMenu.Item
                  data-ui-bridge-id={`terminal.project-remove-${project.id}`}
                  aria-label={`Remove ${project.name} from the list`}
                  title="Remove from the list"
                  // Typing a letter jumps between projects, not to these.
                  textValue=""
                  onSelect={() => {
                    askNextRef.current = project;
                  }}
                  className={`${MENU_ITEM_CLASS} shrink-0 text-muted-foreground data-[highlighted]:text-destructive`}
                >
                  <X className="w-4 h-4" aria-hidden="true" />
                </DropdownMenu.Item>
              </DropdownMenu.Group>
            ))}
            <DropdownMenu.Separator className="h-px bg-border my-1" />
            <DropdownMenu.Item
              data-ui-bridge-id="terminal.project-add-folder"
              onSelect={() => void chooseFolder()}
              className={MENU_ITEM_CLASS}
            >
              <FolderPlus className="w-4 h-4 shrink-0" aria-hidden="true" />
              Add a folder…
            </DropdownMenu.Item>
          </DropdownMenu.Content>
        </DropdownMenu.Portal>
      </DropdownMenu.Root>

      {/* Always in the page, so a screen reader announces what appears in it. */}
      <span
        role="status"
        data-testid="terminal-projects-note"
        className="flex items-center gap-1 text-[10px] text-[#a9b1d6] min-w-0"
      >
        {note && (
          <>
            <span
              className={`truncate max-w-[360px] px-1 ${note.failed ? "text-[#f7768e]" : ""}`}
              title={note.text}
            >
              {note.text}
            </span>
            {note.failed && (
              <button
                type="button"
                onClick={() => setNote(null)}
                aria-label="Dismiss"
                className="shrink-0 rounded text-[#565f89] hover:text-[#c0caf5]"
              >
                <X className="w-3 h-3" aria-hidden="true" />
              </button>
            )}
          </>
        )}
      </span>

      <Dialog.Root
        open={asking !== null}
        onOpenChange={(isOpen) => {
          if (!isOpen && !removing) setAsking(null);
        }}
      >
        <Dialog.Portal>
          <Dialog.Overlay className="fixed inset-0 bg-black/60 z-50" />
          <Dialog.Content
            role="alertdialog"
            data-ui-bridge-id="terminal.project-remove-dialog"
            className="fixed left-1/2 top-1/2 -translate-x-1/2 -translate-y-1/2 z-50 w-[420px] bg-background rounded-lg shadow-xl border border-border p-5 space-y-3"
            onCloseAutoFocus={(e) => {
              e.preventDefault();
              arrowRef.current?.focus();
            }}
          >
            <Dialog.Title className="text-base font-semibold break-words">
              Remove “{asking?.name}” from the list?
            </Dialog.Title>
            <Dialog.Description className="text-sm text-muted-foreground">
              The folder is not deleted, and open terminals keep running.
            </Dialog.Description>
            {removeError && (
              <p role="alert" className="text-sm text-destructive break-words">
                It could not be removed: {removeError}
              </p>
            )}
            <div className="flex justify-end gap-2 pt-1">
              <Dialog.Close asChild>
                <button
                  type="button"
                  data-ui-bridge-id="terminal.project-remove-cancel"
                  disabled={removing}
                  className="btn-secondary"
                >
                  Cancel
                </button>
              </Dialog.Close>
              <button
                type="button"
                data-ui-bridge-id="terminal.project-remove-confirm"
                disabled={removing}
                onClick={() => void confirmRemove()}
                className="btn-danger"
              >
                Remove
              </button>
            </div>
          </Dialog.Content>
        </Dialog.Portal>
      </Dialog.Root>
    </>
  );
}
