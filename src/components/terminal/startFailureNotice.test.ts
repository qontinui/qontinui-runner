// @vitest-environment jsdom
/**
 * A start the runner refuses reaches the person in the window, word for word,
 * through the real `useTerminalManager` hook.
 */

import { act, createElement, useLayoutEffect } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const answers: (() => Promise<unknown>)[] = [];

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn((cmd: string) =>
    cmd === "terminal_create"
      ? answers.shift()!()
      : Promise.resolve({ success: true, data: { terminals: [] } }),
  ),
}));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(() => Promise.resolve(() => {})) }));
vi.mock("@qontinui/ui-bridge", () => ({ useUIElement: () => ({ ref: () => {} }) }));

import { ToastProvider } from "@/contexts/ToastContext";
import { CRITICAL_REFUSAL_PREFIX, resolvePendingResourceBlock } from "@/lib/resourceGuard";
import { StartFailureNotice } from "./StartFailureNotice";
import { useTerminalManager } from "./useTerminalManager";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const gone = (folder: string) =>
  `The folder ${folder} no longer exists, so nothing was started in it.`;

let manager: ReturnType<typeof useTerminalManager>;
function Probe() {
  const current = useTerminalManager("default");
  useLayoutEffect(() => {
    manager = current;
  });
  return current.startFailures.length > 0
    ? createElement(StartFailureNotice, {
        failures: current.startFailures,
        onDismiss: current.dismissStartFailures,
      })
    : null;
}

let root: Root;
let page: HTMLElement;
const shown = () => [...page.querySelectorAll("li")].map((li) => li.textContent);

beforeEach(async () => {
  answers.length = 0;
  page = document.createElement("div");
  root = createRoot(page);
  await act(async () => {
    root.render(createElement(ToastProvider, { showToast: () => {} }, createElement(Probe)));
  });
});
afterEach(() => act(() => root.unmount()));

it("shows each refused folder once, and the other tabs still open", async () => {
  const created = { id: "t1", title: "t", isAlive: true, createdAt: 1 };
  answers.push(
    () => Promise.reject(gone("/w/a")),
    () => Promise.resolve({ success: true, data: created }),
    () => Promise.reject(gone("/w/b")),
    () => Promise.reject(gone("/w/a")),
  );
  const ids: (string | null)[] = [];
  for (let i = 0; i < 4; i++) {
    await act(async () => {
      ids.push(await manager.createTerminal());
    });
  }
  expect(ids).toEqual([null, "t1", null, null]);
  expect(shown()).toEqual([gone("/w/a"), gone("/w/b")]);

  act(() => page.querySelector("button")!.click());
  expect(shown()).toEqual([]);
});

it("shows a start the runner answered with no, unless the caller shows it itself", async () => {
  const no = () => Promise.resolve({ success: false, message: "The page is closed." });
  answers.push(no, () => Promise.reject(gone("/w/a")), no);
  const heard: string[] = [];
  const onNotCreated = (why: string) => heard.push(why);
  const start = (source?: { onNotCreated: typeof onNotCreated }) =>
    act(async () => {
      await manager.createTerminal(undefined, undefined, undefined, source);
    });
  await start({ onNotCreated });
  await start({ onNotCreated });
  expect(heard).toEqual(["The page is closed.", gone("/w/a")]);
  expect(shown()).toEqual([]);

  await start();
  expect(shown()).toEqual(["The page is closed."]);
});

it("says nothing more about a start the person declined in the resource dialog", async () => {
  answers.push(() => Promise.reject(`${CRITICAL_REFUSAL_PREFIX}free_commit_bytes: too little`));
  let created: Promise<string | null>;
  await act(async () => {
    created = manager.createTerminal();
    await Promise.resolve();
  });
  await act(async () => {
    resolvePendingResourceBlock(false);
    await created;
  });
  expect(shown()).toEqual([]);
});
