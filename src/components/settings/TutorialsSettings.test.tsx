// @vitest-environment jsdom
/**
 * The tutorials list is a Settings panel: it is listed there, lists every
 * tutorial, and a tutorial can be started from it, by a person and by the UI
 * Bridge. A tutorial about no page of its own stays on that panel.
 */
import { act, useEffect } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn(async () => null) }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));

interface Registration {
  id: string;
  actions?: Array<{ id: string; handler: (params?: unknown) => unknown }>;
}
const registered = vi.hoisted(() => {
  // Vite's `define` supplies it; the vitest config has no such define.
  (globalThis as { __APP_VERSION__?: string }).__APP_VERSION__ = "0.0.0-test";
  return new Map<string, unknown>();
});
vi.mock("@qontinui/ui-bridge", async (original) => ({
  ...(await original<typeof import("@qontinui/ui-bridge")>()),
  useUIComponent: (opts: { id: string }) => {
    registered.set(opts.id, opts);
  },
}));

import { PAGE_TO_TAB } from "@/components/app/useAppNavigation";
import { tutorials } from "@/components/tutorial/data";
import { TutorialProvider, useActiveTutorial, useTutorial } from "@/contexts/TutorialContext";
import { FeatureDisclosureProvider } from "@/contexts/FeatureDisclosureContext";
import { Settings } from "./Settings";
import { TUTORIALS_COMPONENT_ID } from "./TutorialsSettings";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

let host: HTMLDivElement;
let root: Root;
const onNavigate = vi.fn();

let context: ReturnType<typeof useTutorial>;
function Running() {
  const tutorial = useTutorial();
  useEffect(() => {
    context = tutorial;
  });
  return <output>{useActiveTutorial().tutorial?.id}</output>;
}
const running = () => host.querySelector("output")!.textContent;

const start = (id: string) =>
  host.querySelector<HTMLButtonElement>(`[data-ui-bridge-id="tutorials.start-${id}"]`);
const restart = (id: string) =>
  host.querySelector<HTMLButtonElement>(`[data-ui-bridge-id="tutorials.restart-${id}"]`);
const action = (id: string) =>
  (registered.get(TUTORIALS_COMPONENT_ID) as Registration).actions!.find((a) => a.id === id)!;

beforeEach(() => {
  localStorage.clear();
  onNavigate.mockClear();
  registered.clear();
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
  act(() =>
    root.render(
      <FeatureDisclosureProvider>
        <TutorialProvider onNavigate={onNavigate}>
          <Running />
          <Settings defaultTab="general" onLog={() => {}} onDebugModeChange={() => {}} />
        </TutorialProvider>
      </FeatureDisclosureProvider>,
    ),
  );
  const tab = [...host.querySelectorAll<HTMLButtonElement>('[role="tab"]')].find(
    (b) => b.textContent === "Tutorials",
  );
  act(() => tab!.click());
});

afterEach(() => {
  act(() => root.unmount());
  host.remove();
});

describe("Settings → Tutorials", () => {
  it("lists every tutorial once, with a button that starts it", () => {
    const ids = [...host.querySelectorAll<HTMLElement>("[data-ui-bridge-id]")]
      .map((el) => el.dataset.uiBridgeId!)
      .filter((id) => id.startsWith("tutorials.start-"))
      .map((id) => id.slice("tutorials.start-".length));
    expect([...ids].sort()).toEqual(tutorials.map((t) => t.id).sort());
  });

  it("starts a tutorial, opens its page, and then offers to resume it", () => {
    act(() => start("getting-started")!.click());
    expect(running()).toBe("getting-started");
    const { focusPage } = tutorials.find((t) => t.id === "getting-started")!;
    expect(onNavigate.mock.calls).toEqual(focusPage ? [[focusPage]] : []);
    expect(start("getting-started")!.textContent).toContain("Resume");
  });

  it("resumes a tutorial at the step it was left on, and restarts it at the first", () => {
    const leaveAtThirdStep = () => {
      act(() => context.goToStep(2));
      act(() => context.closeTutorial());
      expect(running()).toBe("");
    };
    act(() => start("getting-started")!.click());
    leaveAtThirdStep();

    act(() => start("getting-started")!.click());
    expect(running()).toBe("getting-started");
    expect(context.currentStepIndex).toBe(2);
    leaveAtThirdStep();

    act(() => restart("getting-started")!.click());
    expect(running()).toBe("getting-started");
    expect(context.currentStepIndex).toBe(0);

    // The saved step is gone too, not only the one on screen.
    act(() => context.skipTutorial());
    act(() => start("getting-started")!.click());
    expect(context.currentStepIndex).toBe(0);
  });

  it("reviews a completed tutorial from its first step and keeps it completed", () => {
    act(() => start("getting-started")!.click());
    act(() => context.goToStep(context.currentTutorial!.steps.length - 1));
    act(() => context.completeTutorial());
    expect(start("getting-started")!.textContent).toContain("Review Again");

    act(() => start("getting-started")!.click());
    expect(running()).toBe("getting-started");
    expect(context.currentStepIndex).toBe(0);
    expect(context.isTutorialCompleted("getting-started")).toBe(true);
  });

  it("reviews a completed tutorial from its first step by its UI Bridge action too", () => {
    const startByAction = () =>
      act(() => void action("start-tutorial").handler({ tutorialId: "getting-started" }));
    startByAction();
    act(() => context.goToStep(2));
    act(() => context.closeTutorial());
    startByAction();
    expect(context.currentStepIndex).toBe(2);

    act(() => context.goToStep(context.currentTutorial!.steps.length - 1));
    act(() => context.completeTutorial());
    startByAction();
    expect(running()).toBe("getting-started");
    expect(context.currentStepIndex).toBe(0);
  });

  it("starts a tutorial by its UI Bridge action, and refuses an unknown id", () => {
    act(() => void action("start-tutorial").handler({ tutorialId: "action-plan" }));
    expect(running()).toBe("action-plan");
    expect(() => action("start-tutorial").handler({ tutorialId: "nope" })).toThrow("nope");
    expect(action("list-tutorials").handler()).toContainEqual(
      expect.objectContaining({ id: "action-plan", inProgress: true }),
    );
  });

  it("keeps a tutorial about no single page on the list it starts from", () => {
    const actionPlan = tutorials.find((t) => t.id === "action-plan")!;
    expect(actionPlan.focusPage).toBe("settings-tutorials");
    expect(PAGE_TO_TAB["settings-tutorials"]).toBe("settings-tutorials");
  });

  // A tutorial opens its page through PAGE_TO_TAB alone; an id it lacks does nothing.
  it("sends no tutorial to a page that is gone or that navigation does not know", () => {
    for (const { id, focusPage } of tutorials) {
      if (!focusPage) continue;
      const tab = PAGE_TO_TAB[focusPage];
      expect(tab, `${id} -> ${focusPage}`).toBeTruthy();
      expect(tab, `${id} -> ${focusPage}`).not.toBe("terminal");
    }
  });
});
