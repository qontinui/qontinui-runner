// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

import { EmptyTerminalPage } from "./EmptyTerminalPage";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

let host: HTMLDivElement;
let root: Root;
const onOpenTerminal = vi.fn();
const onStartClaude = vi.fn();
const button = (id: string) =>
  host.querySelector<HTMLButtonElement>(`[data-ui-bridge-id="terminal.project-${id}"]`)!;

beforeEach(() => {
  onOpenTerminal.mockReset().mockResolvedValue(["t-1"]);
  onStartClaude.mockReset().mockResolvedValue(["t-1"]);
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
  show("p-shop");
});

const PAGES = [{ id: "default" }, { id: "p-shop", defaultWorkingDir: "D:/work/shop" }];
function show(pageId: string) {
  act(() =>
    root.render(
      <EmptyTerminalPage
        pages={PAGES}
        pageId={pageId}
        onOpenTerminal={onOpenTerminal}
        onStartClaude={onStartClaude}
      />,
    ),
  );
}
const alert = () => host.querySelector('[role="alert"]')?.textContent ?? null;

afterEach(() => {
  act(() => root.unmount());
  host.remove();
});

it("names the folder and offers both starts", async () => {
  expect(host.textContent).toContain("D:/work/shop");
  expect(button("open-terminal").textContent).toBe("Open a terminal here");
  expect(button("start-claude").textContent).toBe("Start Claude here");
  await act(async () => button("open-terminal").click());
  expect(onOpenTerminal).toHaveBeenCalledTimes(1);
  await act(async () => button("start-claude").click());
  expect(onStartClaude).toHaveBeenCalledTimes(1);
});

it("starts once however often it is clicked, and can be used again after a failed start", async () => {
  let done!: (started: string[]) => void;
  onOpenTerminal.mockReturnValue(new Promise((r) => (done = r)));
  act(() => button("open-terminal").click());
  act(() => button("open-terminal").click());
  act(() => button("start-claude").click());
  expect(onOpenTerminal).toHaveBeenCalledTimes(1);
  expect(onStartClaude).not.toHaveBeenCalled();
  await act(async () => done([]));
  expect(button("open-terminal").disabled).toBe(false);
});

it("offers them on a project's page only", () => {
  show("default");
  expect(button("open-terminal")).toBeNull();
  expect(host.textContent).toContain("No terminals open. Press");
});

it("says when nothing was started", async () => {
  await act(async () => button("open-terminal").click());
  expect(alert()).toBeNull();
  onOpenTerminal.mockResolvedValue([]);
  await act(async () => button("open-terminal").click());
  expect(alert()).toContain("Nothing was started");
});

it("says why a start failed, until the next one", async () => {
  onStartClaude.mockRejectedValue(new Error("no such folder"));
  await act(async () => button("start-claude").click());
  expect(alert()).toBe("Nothing was started: no such folder");
  expect(button("start-claude").disabled).toBe(false);
  await act(async () => button("open-terminal").click());
  expect(alert()).toBeNull();
});
