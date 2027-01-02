import type { SavedProject } from "@/hooks/useSavedProjects";

/** A project as the setup's scan and clone commands report it. */
export interface SetupProject {
  path: string;
  name: string;
  type: string;
  manifest: string;
}

/**
 * Map a found project to the persistence wire shape. `type` -> `projectType` is
 * the camelCase JSON contract of the saved-project commands.
 *
 * `id` is left empty: the caller has no identity to assign, and the commands
 * mint a UUID for every entry that arrives without one
 * (`commands::saved_projects`).
 */
export function toSavedProject(project: SetupProject): SavedProject {
  return {
    id: "",
    path: project.path,
    name: project.name,
    projectType: project.type,
    manifest: project.manifest,
  };
}

/**
 * The selection in the order the step lists its rows, so that its first entry is
 * the first row still selected. Selected projects with no row come last.
 */
export function inShownOrder(
  selected: readonly SetupProject[],
  shown: readonly SetupProject[],
): SetupProject[] {
  const row = (p: SetupProject) => {
    const i = shown.findIndex((s) => s.path === p.path);
    return i < 0 ? shown.length : i;
  };
  return [...selected].sort((a, b) => row(a) - row(b));
}
