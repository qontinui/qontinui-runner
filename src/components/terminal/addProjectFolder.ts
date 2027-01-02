import { invoke } from "@tauri-apps/api/core";

import { toSavedProject } from "@/components/setup-wizard/setupProject";
import { findProjectByPath, readSavedProjects, type SavedProject } from "@/hooks/useSavedProjects";
import { createLogger } from "@/lib/logger";
import { describeThrown } from "@/lib/utils";

const log = createLogger("addProjectFolder");

/** The last segment of a folder's path, or the path itself for a drive root. */
export function folderName(path: string): string {
  const segments = path.split(/[\\/]+/).filter(Boolean);
  return segments.length > 1 ? segments[segments.length - 1] : path;
}

/** The project's type, or "unknown". It is a label, so a failed read adds the folder anyway. */
async function detectType(path: string): Promise<string> {
  try {
    const found = await invoke<{ key?: string } | null>("detect_project_framework_for_setup", {
      projectPath: path,
    });
    return found?.key || "unknown";
  } catch (err) {
    log.warn("Could not detect the project type", describeThrown(err, path));
    return "unknown";
  }
}

/**
 * Save exactly the folder `path` as a project — no search inside it — and return
 * its stored record. Throws, with a sentence for the person, when it is not in
 * the list afterwards.
 */
export async function addProjectFolder(
  path: string,
): Promise<{ project: SavedProject; alreadyListed: boolean }> {
  const listed = findProjectByPath(await readSavedProjects(), path);
  if (listed) return { project: listed, alreadyListed: true };

  await invoke<void>("add_saved_project", {
    project: toSavedProject({
      path,
      name: folderName(path),
      type: await detectType(path),
      manifest: "",
    }),
  });
  const project = findProjectByPath(await readSavedProjects(), path);
  if (!project) {
    // The runner also resolves drive aliases, which a path here cannot, and adds
    // nothing for a folder it already knows under another path.
    throw new Error("it is already in the list under another path");
  }
  return { project, alreadyListed: false };
}
