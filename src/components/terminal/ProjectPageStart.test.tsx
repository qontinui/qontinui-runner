// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

import { ProjectPageStart } from "./ProjectPageStart";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

let host: HTMLDivElement;
let root: Root;
const onOpenTerminal = vi.fn();
const onStartClaude = vi.fn();
const button = (id: string) =>
  host.querySelector<HTMLButtonElement>(`[data-ui-bridge-id="terminal.project-${id}"]`)!;

beforeEach(() => {
  onOpenTerminal.mockReset().mockResolvedValue([]);
  onStartClaude.mockReset().mockResolvedValue([]);
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
  act(() =>
    root.render(
      <ProjectPageStart
        folder="D:/work/shop"
        onOpenTerminal={onOpenTerminal}
        onStartClaude={onStartClaude}
      />,
    ),
  );
});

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
  let done!: () => void;
  onOpenTerminal.mockReturnValue(new Promise<void>((r) => (done = r)));
  act(() => button("open-terminal").click());
  act(() => button("open-terminal").click());
  act(() => button("start-claude").click());
  expect(onOpenTerminal).toHaveBeenCalledTimes(1);
  expect(onStartClaude).not.toHaveBeenCalled();
  await act(async () => done());
  expect(button("open-terminal").disabled).toBe(false);
});
