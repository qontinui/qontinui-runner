import { activateSavedProject } from "@/components/terminal/activeProject";
import { findProjectByPath, readSavedProjects } from "@/hooks/useSavedProjects";
import { createLogger } from "@/lib/logger";
import { describeThrown } from "@/lib/utils";
import type { SetupProject } from "./setupProject";

const log = createLogger("openSetupProject");

const ADD_IT_THERE = 'Use the arrow beside "+" above the terminals to add its folder.';

/** What the setup says when the chosen projects could not be stored. */
export const PROJECTS_NOT_SAVED =
  "Your projects could not be saved, so the Terminal opens without one. " +
  'Use the arrow beside "+" above the terminals to add a folder.';

/**
 * The end of the setup: open the first selected project in the Terminal.
 *
 * The list is read again because the setup's own objects carry no id, and a
 * project without one cannot be bound to a terminal page. Returns what to tell
 * the person when no project was opened, or `null` when there is nothing to say.
 */
export async function openSetupProject(
  selected: readonly SetupProject[],
  saveFailed: boolean,
): Promise<string | null> {
  const first = selected[0];
  if (!first) return null;
  if (saveFailed) return PROJECTS_NOT_SAVED;
  try {
    const project = findProjectByPath(await readSavedProjects(), first.path);
    if (project?.id) {
      activateSavedProject(project);
      return null;
    }
  } catch (err) {
    log.error("Could not read the saved projects", describeThrown(err, "unknown error"));
    return `The saved projects could not be read, so the Terminal opens without “${first.name}”. ${ADD_IT_THERE}`;
  }
  return `“${first.name}” is not in the saved projects, so the Terminal opens without it. ${ADD_IT_THERE}`;
}
