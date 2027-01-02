/**
 * One line on the page that says what an action did, or why it failed and what
 * is left. For pages whose only other trace of it would be the log.
 */

import { cn } from "@/lib/utils";

export interface ActionResult {
  ok: boolean;
  text: string;
}

export function ActionResultLine({
  result,
  className,
}: {
  result: ActionResult | null;
  className?: string;
}) {
  if (!result) return null;
  return (
    <p
      role={result.ok ? "status" : "alert"}
      className={cn(
        "text-sm break-words",
        result.ok ? "text-green-500" : "text-destructive",
        className,
      )}
    >
      {result.text}
    </p>
  );
}
