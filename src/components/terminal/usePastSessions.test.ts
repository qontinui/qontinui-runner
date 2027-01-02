import { beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

import { readPastSession } from "./usePastSessions";

const row = (claudeSessionId: string) => ({ claudeSessionId, resumeName: `n-${claudeSessionId}` });

describe("readPastSession", () => {
  beforeEach(() => invoke.mockReset());

  it("answers the session's own row, and `null` when the history has none", async () => {
    invoke.mockResolvedValue({ success: true, data: { sessions: [row("a"), row("b")] } });
    expect(await readPastSession("b")).toStrictEqual(row("b"));
    expect(await readPastSession("c")).toBeNull();
    expect(invoke).toHaveBeenCalledWith("terminal_session_list_history", {
      opts: { includeShells: true },
    });
  });

  it.each([
    ["a refused read", { success: false, message: "store offline" }, /store offline/],
    ["a payload that is no list", { success: true, data: { nope: 1 } }, /could not be read/],
  ])("throws on %s: unreadable is not `no record`", async (_name, response, message) => {
    invoke.mockResolvedValue(response);
    await expect(readPastSession("a")).rejects.toThrow(message);
  });
});
