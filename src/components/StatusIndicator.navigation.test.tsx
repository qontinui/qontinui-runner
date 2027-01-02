// @vitest-environment jsdom
/** The status bar as the home of the navigation: who leads it and who gives way. */
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(() => Promise.resolve(() => {})) }));
// The doctor badge polls the backend; it is not what these tests are about.
vi.mock("./doctor", () => ({ DoctorHealthBadge: () => null }));

import StatusIndicator from "./StatusIndicator";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

let host: HTMLDivElement;
let root: Root;

beforeEach(() => {
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
});
afterEach(async () => {
  await act(async () => root.unmount());
  host.remove();
});

it("leads with the navigation, and only the runner and project names shrink", async () => {
  await act(async () =>
    root.render(
      <StatusIndicator
        navigation={<nav>switch</nav>}
        pythonStatus="running"
        executionActive={false}
      />,
    ),
  );
  const names = { runner: "a-runner-name-".repeat(8), project: "a-project-name-".repeat(8) };
  act(() => {
    window.dispatchEvent(new CustomEvent("runner-name-changed", { detail: names.runner }));
    window.dispatchEvent(
      new CustomEvent("project-selection-changed", {
        detail: { projectId: "p", projectName: names.project },
      }),
    );
  });

  const bar = host.querySelector("nav")!.parentElement!;
  expect(bar.firstElementChild!.tagName).toBe("NAV");
  expect(bar.className).toContain("[&>*]:shrink-0");
  const shrinking = [...bar.children].filter((c) => c.classList.contains("shrink!"));
  const labels = shrinking.map((c) => c.querySelector<HTMLElement>("[data-content-label]")!);
  expect(labels.map((l) => l.dataset.contentLabel)).toEqual(["runner name", "project name"]);
  expect(labels.map((l) => l.title)).toEqual([names.runner, names.project]);
  for (const label of labels) expect(label.classList.contains("truncate")).toBe(true);
});
