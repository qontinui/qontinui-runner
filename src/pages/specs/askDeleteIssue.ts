import type { KnownIssue } from "@qontinui/shared-types";
import { confirmAction } from "@/components/ui/confirmAction";

/** Asks before a known issue is deleted, for both lists on the Specs page. */
export async function askDeleteIssue(issue: KnownIssue): Promise<boolean> {
  const instead =
    issue.status === "active" ? " To keep it on record once it is solved, resolve it instead." : "";
  return await confirmAction({
    title: `Delete the issue "${issue.title}"?`,
    message: `Its description and details are deleted.${instead} This cannot be undone.`,
    confirmText: "Delete",
  });
}
