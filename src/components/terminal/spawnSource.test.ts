// @vitest-environment jsdom
/**
 * What the runner is told about who started a terminal, through the real
 * `useTerminalManager` hook and the real resource gate.
 */

import { act, createElement, useLayoutEffect } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const sent: { startedByPerson?: unknown; resourceOverride?: unknown }[] = [];
const answers: (() => Promise<unknown>)[] = [];

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn((cmd: string, args?: Record<string, unknown>) => {
    if (cmd !== "terminal_create") {
      return Promise.resolve({ success: true, data: { terminals: [] } });
    }
    sent.push(args ?? {});
    const created = { id: `t${sent.length}`, title: "t", isAlive: true, createdAt: 1 };
    return answers.shift()?.() ?? Promise.resolve({ success: true, data: created });
  }),
}));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(() => Promise.resolve(() => {})) }));

import { ToastProvider } from "@/contexts/ToastContext";
import {
  CRITICAL_REFUSAL_PREFIX,
  resolvePendingResourceBlock,
  usePendingResourceBlock,
} from "@/lib/resourceGuard";
import { personActsNow, personBehind } from "./spawnSource";
import { useTerminalManager } from "./useTerminalManager";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

/** A click lasts a few seconds; then the webview says that nobody acts. */
function personActs(isActive: boolean | undefined) {
  Object.defineProperty(navigator, "userActivation", {
    configurable: true,
    value: isActive === undefined ? undefined : { isActive, hasBeenActive: true },
  });
}

let manager: ReturnType<typeof useTerminalManager>;
let blocked = false;
function Probe() {
  const current = useTerminalManager("default");
  const block = usePendingResourceBlock();
  useLayoutEffect(() => {
    manager = current;
    blocked = block !== null;
  });
  return null;
}

let root: Root;
beforeEach(async () => {
  sent.length = 0;
  answers.length = 0;
  root = createRoot(document.createElement("div"));
  await act(async () => {
    root.render(createElement(ToastProvider, { showToast: () => {} }, createElement(Probe)));
  });
});
afterEach(() => {
  act(() => root.unmount());
  personActs(undefined);
});

describe("createTerminal tells the runner whether a person is behind it", () => {
  it("says yes after a click, and no when the window acts by itself", async () => {
    personActs(true);
    await act(() => manager.createTerminal());
    personActs(false);
    await act(() => manager.createTerminal());
    expect(sent.map((args) => args.startedByPerson)).toEqual([true, false]);
  });

  it("does not guess when the webview cannot tell", async () => {
    personActs(undefined);
    await act(() => manager.createTerminal());
    expect(sent.map((args) => args.startedByPerson)).toEqual([null]);
  });

  it("still says yes when the resource dialog stayed open longer than a click counts", async () => {
    answers.push(() => Promise.reject(`${CRITICAL_REFUSAL_PREFIX}free_commit_bytes: too little`));
    personActs(true);
    let created: Promise<string | null>;
    await act(async () => {
      created = manager.createTerminal();
      await Promise.resolve();
    });
    expect(blocked).toBe(true);
    personActs(false);
    await act(async () => {
      resolvePendingResourceBlock(true);
      await created;
    });
    expect(sent).toMatchObject([
      { startedByPerson: true },
      { startedByPerson: true, resourceOverride: true },
    ]);
  });

  it("takes the word of a caller that asked at the click", async () => {
    personActs(false);
    await act(() => manager.createTerminal("a", undefined, undefined, { startedByPerson: true }));
    personActs(true);
    await act(() => manager.createTerminal("b", undefined, undefined, { startedByPerson: false }));
    await act(() => manager.createTerminal("c", undefined, undefined, { startedByPerson: null }));
    expect(sent.map((args) => args.startedByPerson)).toEqual([true, false, null]);
  });
});

describe("createTerminal says why it created nothing", () => {
  const whyNot = async () => {
    const onNotCreated = vi.fn();
    await act(async () => {
      const created = manager.createTerminal("a", undefined, undefined, { onNotCreated });
      await Promise.resolve();
      if (blocked) resolvePendingResourceBlock(false);
      await created;
    });
    return onNotCreated.mock.calls;
  };

  it("in the words of the runner", async () => {
    const gone = "The folder /work/a no longer exists, so nothing was started in it.";
    answers.push(() => Promise.reject(gone));
    expect(await whyNot()).toEqual([[gone]]);
    answers.push(() => Promise.resolve({ success: false, message: "no more terminals" }));
    expect(await whyNot()).toEqual([["no more terminals"]]);
  });

  it("and nothing when it did", async () => {
    expect(await whyNot()).toEqual([]);
  });
});

describe("personBehind", () => {
  it("looks for itself only when the caller says nothing", () => {
    personActs(true);
    expect(personActsNow()).toBe(true);
    expect(personBehind()).toBe(true);
    expect(personBehind({})).toBe(true);
    expect(personBehind({ startedByPerson: false })).toBe(false);
    expect(personBehind({ startedByPerson: null })).toBeNull();
  });
});
