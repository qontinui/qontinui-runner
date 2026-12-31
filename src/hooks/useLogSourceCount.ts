import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

/**
 * How many enabled log sources the Error Monitor can read; `null` until the
 * runner has answered, `"unread"` when it could not say.
 */
export function useLogSourceCount(): number | "unread" | null {
  const [count, setCount] = useState<number | "unread" | null>(null);
  useEffect(() => {
    let gone = false;
    type Answer = { data?: { sources?: { enabled?: boolean }[] } | null };
    invoke<Answer>("get_global_log_sources")
      .then(({ data }) => {
        const enabled = data?.sources?.filter((source) => source.enabled !== false);
        if (!gone) setCount(enabled ? enabled.length : "unread");
      })
      .catch((err) => {
        console.error("Failed to read the log sources:", err);
        if (!gone) setCount("unread");
      });
    return () => {
      gone = true;
    };
  }, []);
  return count;
}
