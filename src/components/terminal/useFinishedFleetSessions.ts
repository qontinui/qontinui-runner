import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

import { createLogger } from "@/lib/logger";
import type { FleetSessionsResponse } from "./useFleetSessions";
import { walkFinishedAcrossTenants, type FinishedFleetRead } from "./remoteSessionEndView";

const logger = createLogger("useFinishedFleetSessions");

/**
 * The fleet's finished sessions whose tab is still open, as one server-side
 * set: `GET /coord/sessions/fleet?left_open=true` walked to the end (bounded),
 * independent of whatever filters the picker's own list carries — "Close all
 * finished" must not mean "close the finished ones that happen to be on the
 * page you loaded".
 *
 * The read is `unavailable` — never a candidate list — when coord is too old
 * for the question, does not name this runner's device (`callerDeviceId` null)
 * or cannot read the device identity columns: the bulk end must never be able
 * to reach a LOCAL session this way, and without the last two it cannot tell
 * one from a remote one. An `ok` read carries the `callerDeviceId` that
 * `closeAllFinishedCandidates` excludes by.
 *
 * `tenants` is the set the Fleet view reads (one walk each, merged), so "Close
 * all finished" covers exactly the tenants the operator is looking at and each
 * row ends under the tenant it was listed under.
 */
export function useFinishedFleetSessions(tenants: readonly (string | null)[]): {
  read: FinishedFleetRead;
  /** Re-walk, and resolve with the fresh read (also stored as `read`). */
  refresh: () => Promise<FinishedFleetRead>;
} {
  const [read, setRead] = useState<FinishedFleetRead>({ kind: "loading" });
  const generation = useRef(0);
  /** The tenant set as one comparable string — callers pass fresh arrays. */
  const tenantsKey = JSON.stringify(tenants);

  /** One walk. Sets state only once it settles, and only if still the newest. */
  const load = useCallback(async (): Promise<FinishedFleetRead> => {
    const mine = ++generation.current;
    const result = await walkFinishedAcrossTenants(
      JSON.parse(tenantsKey) as (string | null)[],
      (tenant, page) =>
        invoke<FleetSessionsResponse>("fleet_sessions_list", { args: { ...page, tenant } }),
    );
    if (result.kind === "error") {
      logger.warn("the finished sessions on other computers could not be read:", result.message);
    }
    if (generation.current === mine) setRead(result);
    return result;
  }, [tenantsKey]);

  // The initial state is already `loading`, so the mount read needs no reset.
  useEffect(() => {
    void load();
  }, [load]);

  const refresh = useCallback(async () => {
    setRead({ kind: "loading" });
    return load();
  }, [load]);

  return { read, refresh };
}
