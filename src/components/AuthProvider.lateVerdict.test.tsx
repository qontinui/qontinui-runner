// @vitest-environment jsdom
/**
 * A signed-in runner must leave "Checking authentication…" whenever the backend
 * has answered, even if the command reply is slower than the probe timeout or
 * never reaches the page. Rendered through the REAL AuthProvider with `invoke`
 * and the Tauri event bus mocked.
 */

import { act, useEffect } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { AuthContextValue, AuthStatus } from "../types";

type Handler = (e: { payload: unknown }) => void;
const listeners = new Map<string, Set<Handler>>();
const invokeMock = vi.fn();
let tier: string;

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args),
}));
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn((event: string, handler: Handler) => {
    const set = listeners.get(event) ?? new Set<Handler>();
    listeners.set(event, set);
    set.add(handler);
    return Promise.resolve(() => set.delete(handler));
  }),
}));
vi.mock("@/hooks/useRunnerTier", () => ({
  useRunnerTier: () => ({
    tier,
    tierKnown: true,
    loading: false,
    error: null,
  }),
}));

import { AuthProvider, useAuth } from "./AuthProvider";
import { AUTH_STATUS_VERDICT_EVENT } from "@/lib/authProbeLedger";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const USER = { id: "u1", email: "u@example.com", name: "U" };
const SIGNED_IN: AuthStatus = { authenticated: true, user: USER, device_info: null };
const SIGNED_IN_NO_PROFILE: AuthStatus = { ...SIGNED_IN, user: null };

interface Probe {
  token: string;
  reply: (status: AuthStatus) => void;
}

let probes: Probe[];
let auth: AuthContextValue;
let root: Root;
let finishLogout: () => void;

function Capture() {
  const value = useAuth();
  useEffect(() => {
    auth = value;
  }, [value]);
  return null;
}

const advance = (ms: number) => act(async () => void (await vi.advanceTimersByTimeAsync(ms)));
const reply = (probe: Probe, status: AuthStatus) => act(async () => probe.reply(status));
const push = (probeToken: string, status: AuthStatus) =>
  act(async () => {
    for (const handler of listeners.get(AUTH_STATUS_VERDICT_EVENT) ?? []) {
      handler({ payload: { probe_token: probeToken, status } });
    }
  });
const render = () =>
  act(async () =>
    root.render(
      <AuthProvider>
        <Capture />
      </AuthProvider>,
    ),
  );
const switchTier = (next: string) => {
  tier = next;
  return render();
};
const stillChecking = () => auth.loading || auth.authResolving || auth.authProbeUnresolved;

beforeEach(async () => {
  vi.useFakeTimers();
  listeners.clear();
  probes = [];
  invokeMock.mockReset();
  invokeMock.mockImplementation((cmd: string, args?: { probeToken: string }) => {
    if (cmd === "logout") return new Promise<void>((resolve) => (finishLogout = resolve));
    if (cmd !== "check_auth_status") return Promise.resolve();
    return new Promise<AuthStatus>((resolve) => {
      probes.push({ token: args!.probeToken, reply: resolve });
    });
  });
  tier = "qontinui_account";
  root = createRoot(document.createElement("div"));
  await render();
});

afterEach(async () => {
  await act(async () => root.unmount());
  vi.useRealTimers();
});

describe("AuthProvider with slow or missing replies", () => {
  it("applies a reply that arrives after the probe timed out, and stops probing", async () => {
    await advance(20_000);
    expect(stillChecking()).toBe(true);

    await reply(probes[0]!, SIGNED_IN);
    expect(stillChecking()).toBe(false);
    expect(auth.authStatus).toEqual(SIGNED_IN);

    const issued = probes.length;
    await advance(120_000);
    expect(probes.length).toBe(issued);
    expect(stillChecking()).toBe(false);
  });

  it("settles on the pushed verdict when no reply ever arrives", async () => {
    await push(probes[0]!.token, SIGNED_IN_NO_PROFILE);
    expect(stillChecking()).toBe(false);
    expect(auth.authStatus?.authenticated).toBe(true);

    await advance(120_000);
    expect(probes.length).toBe(1);
    expect(stillChecking()).toBe(false);
    expect(auth.error).toBeNull();
  });

  it("adds the profile when the reply follows the event, and an event never blanks it", async () => {
    await push(probes[0]!.token, SIGNED_IN_NO_PROFILE);
    await reply(probes[0]!, SIGNED_IN);
    expect(auth.authStatus?.user).toEqual(USER);

    await act(async () => void auth.refreshAuth());
    await push(probes[1]!.token, SIGNED_IN_NO_PROFILE);
    expect(auth.authStatus?.user).toEqual(USER);
  });

  it("does not let an answer from before a sign-out sign the user back in", async () => {
    await act(async () => void auth.logout());
    await act(async () => finishLogout());
    await reply(probes[0]!, SIGNED_IN);
    await push(probes[0]!.token, SIGNED_IN);
    expect(auth.authStatus?.authenticated).toBe(false);
    expect(stillChecking()).toBe(false);
  });

  it("ignores a verdict pushed for another window's probe", async () => {
    await push("another-page:1", SIGNED_IN);
    expect(auth.authStatus).toBeNull();
    expect(stillChecking()).toBe(true);
  });

  it("does not let a slow sign-out reply override a newer sign-in", async () => {
    await reply(probes[0]!, SIGNED_IN);
    await act(async () => void auth.logout());
    await act(async () => void window.dispatchEvent(new Event("runner-tier-changed")));
    await reply(probes[1]!, SIGNED_IN);
    await act(async () => finishLogout());
    expect(auth.authStatus?.authenticated).toBe(true);
    // The overlap is ambiguous, so the page asks once more and believes that.
    expect(probes.length).toBe(3);
    await reply(probes[2]!, { ...SIGNED_IN, authenticated: false, user: null });
    expect(auth.authStatus?.authenticated).toBe(false);
  });

  it("lets only the re-check answer when a probe overlapped the sign-out", async () => {
    await reply(probes[0]!, SIGNED_IN);
    await act(async () => void auth.logout());
    await act(async () => void window.dispatchEvent(new Event("runner-tier-changed")));
    await act(async () => finishLogout());
    await reply(probes[1]!, SIGNED_IN);
    expect(auth.authStatus?.authenticated).toBe(false);
    await reply(probes[2]!, SIGNED_IN);
    expect(auth.authStatus?.authenticated).toBe(true);
  });

  it("keeps re-checking when an overlapping probe was answered by event before the sign-out", async () => {
    await reply(probes[0]!, SIGNED_IN);
    await act(async () => void auth.logout());
    await act(async () => void window.dispatchEvent(new Event("runner-tier-changed")));
    await push(probes[1]!.token, SIGNED_IN_NO_PROFILE);
    await act(async () => finishLogout());
    expect(probes.length).toBe(3);
    // The same probe's reply may predate the sign-out, so it settles nothing:
    // the re-check must still be retried when its own answer never comes.
    await reply(probes[1]!, SIGNED_IN);
    await advance(60_000);
    expect(probes.length).toBeGreaterThan(3);
    await reply(probes.at(-1)!, { ...SIGNED_IN, authenticated: false, user: null });
    expect(auth.authStatus?.authenticated).toBe(false);
  });

  it("does not return to checking when a tier switch re-probes a signed-in runner", async () => {
    await reply(probes[0]!, SIGNED_IN);
    await switchTier("local");
    await act(async () => void window.dispatchEvent(new Event("runner-tier-changed")));
    await switchTier("qontinui_account");
    expect(probes.length).toBe(3);
    await reply(probes[1]!, SIGNED_IN);
    // The newest probe never answers; the signed-in verdict already stands.
    await advance(120_000);
    expect(probes.length).toBe(3);
    expect(stillChecking()).toBe(false);
    expect(auth.authStatus?.authenticated).toBe(true);
  });

  it("keeps checking, and never reads as signed out, while nothing answers", async () => {
    await advance(300_000);
    expect(stillChecking()).toBe(true);
    expect(auth.authStatus).toBeNull();
    expect(probes.length).toBeGreaterThan(4);
  });
});
