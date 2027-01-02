import { beforeEach, describe, expect, it, vi } from "vitest";

const { tracedFetch } = vi.hoisted(() => ({ tracedFetch: vi.fn() }));
vi.mock("@/lib/runner-api", () => ({ getApiBase: () => "http://runner", tracedFetch }));

import { goToState } from "./goToState";

const answer = (body: unknown) => tracedFetch.mockResolvedValue({ json: async () => body });
const sentBody = () => JSON.parse(tracedFetch.mock.calls[0]![1].body);

describe("goToState", () => {
  beforeEach(() => {
    tracedFetch.mockReset();
    answer({ success: true, data: { success: true, state_id: "Login", error: null } });
  });

  it("sends the state name as state_id, with the chosen monitor", async () => {
    await goToState("Login", 1);
    expect(tracedFetch.mock.calls[0]![0]).toBe("http://runner/go-to-state");
    expect(sentBody()).toEqual({ state_id: "Login", monitor_index: 1 });
  });

  it("leaves the monitor out when none is chosen", async () => {
    await goToState("Login", undefined);
    expect(sentBody()).toEqual({ state_id: "Login" });
  });

  it("fails when the request was handled but the state was not reached", async () => {
    answer({ success: true, data: { success: false, state_id: "Login", error: "not found" } });
    await expect(goToState("Login")).rejects.toThrow("not found");
  });

  it("fails when the request was refused", async () => {
    answer({ success: false, error: "Python executor not running" });
    await expect(goToState("Login")).rejects.toThrow("Python executor not running");
  });
});
