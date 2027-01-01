// @vitest-environment jsdom
/** Every dialog gives the keyboard back to who had it, however it is closed. */

import { useState, type ComponentProps, type ReactNode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import ActionDetailModal from "@/components/ActionDetailModal";
import { StatusPanel } from "@/components/active-dashboard/StatusPanel";
import type { ExecutionState } from "@/components/active-dashboard/types";
import { DomDiffModal } from "@/components/dom-captures/DomDiffModal";
import { GuiAutomationHeader } from "@/components/gui-automation/GuiAutomationHeader";
import ImageDetailModal from "@/components/ImageDetailModal";
import { RAGProjectModal } from "@/components/RAGProjectModal";
import { anEmptyWindow, settle, type Shown } from "@/components/terminal/closing/dom.testkit";
import { ExplorationConfigDialog } from "@/components/ui-bridge/ExplorationConfigDialog";
import { ImageViewerModal } from "@/components/ui-bridge/ImageViewerModal";
import { ConfirmDialog } from "@/components/ui/ConfirmDialog";

vi.mock("@/lib/runner-api", () => ({
  getApiBase: () => "http://runner",
  tracedFetch: () => Promise.reject(new Error("no runner here")),
}));
vi.mock("@tauri-apps/api/event", () => ({ listen: () => Promise.resolve(() => {}) }));

interface Dialog {
  isOpen: boolean;
  onClose: () => void;
}
const nothing = () => {};
type Action = NonNullable<ComponentProps<typeof ActionDetailModal>["action"]>;
const anAction = (metadata?: object) =>
  ({ action_type: "CLICK", timestamp: 1, status: "ok", metadata }) as unknown as Action;

const dialogs: Record<string, (dialog: Dialog) => ReactNode> = {
  RAGProjectModal: (dialog) => <RAGProjectModal {...dialog} />,
  ActionDetailModal: (dialog) => <ActionDetailModal {...dialog} action={anAction()} />,
  ImageDetailModal: (dialog) => (
    <ImageDetailModal
      {...dialog}
      entry={{
        id: "1",
        timestamp: "now",
        node: "n",
        template: "t",
        confidence: 1,
        found: true,
        threshold: 1,
      }}
    />
  ),
  DomDiffModal: (dialog) => (
    <DomDiffModal {...dialog} leftHtml="a" rightHtml="b" leftTitle="A" rightTitle="B" />
  ),
  ExplorationConfigDialog: (dialog) => (
    <ExplorationConfigDialog
      {...dialog}
      onRunExploration={() => Promise.resolve(null)}
      isExploring={false}
      lastResult={null}
    />
  ),
  ImageViewerModal: (dialog) => <ImageViewerModal {...dialog} imageData="" title="Image" />,
  ConfirmDialog: ({ isOpen, onClose }) => (
    <ConfirmDialog
      open={isOpen}
      onClose={onClose}
      onConfirm={onClose}
      title="Delete"
      message="Delete it?"
    />
  ),
};

/** A page with the opening button, which `removed` takes away with the dialog open. */
function Page({ dialog, removed }: { dialog: (d: Dialog) => ReactNode; removed: boolean }) {
  const [isOpen, setIsOpen] = useState(false);
  return (
    <div>
      {!removed && <button id="opener" onClick={() => setIsOpen(true)} />}
      <button id="next" />
      {dialog({ isOpen, onClose: () => setIsOpen(false) })}
    </div>
  );
}

/** Longer than the turn of the event loop that radix waits before it moves the keyboard. */
const turn = () => settle(() => new Promise((done) => setTimeout(done, 20)));
const dialog = () => document.querySelector<HTMLElement>('[role="dialog"]');
const button = (name: string) =>
  [...document.querySelectorAll<HTMLElement>('[role="dialog"] button')].find(
    (b) => b.getAttribute("aria-label") === name || b.textContent === name,
  );
const closeButton = () => button("Close") ?? button("Close modal");
const pressKey = (key: string) =>
  settle(() =>
    document.activeElement?.dispatchEvent(new KeyboardEvent("keydown", { key, bubbles: true })),
  );
const clickOutside = () =>
  settle(() => {
    const at = dialog()?.previousElementSibling ?? document.body;
    at.dispatchEvent(new MouseEvent("pointerdown", { bubbles: true }));
  });

let page: Shown;
beforeEach(() => {
  page = anEmptyWindow();
});
afterEach(() => page.leave());

/** Presses what has this id as a person with a keyboard does. */
async function openFrom(opener: HTMLElement) {
  opener.focus();
  await settle(() => opener.click());
  await turn();
  expect(dialog()).not.toBeNull();
  expect(dialog()?.contains(document.activeElement)).toBe(true);
}

describe.each(Object.entries(dialogs))("%s", (_name, show) => {
  const open = async () => {
    await page.show(<Page dialog={show} removed={false} />);
    await openFrom(document.getElementById("opener")!);
  };
  const expectClosed = async () => {
    await turn();
    expect(dialog()).toBeNull();
  };

  it("has a name for a screen reader", async () => {
    await open();
    const title = document.getElementById(dialog()?.getAttribute("aria-labelledby") ?? "");
    expect(title?.textContent).toBeTruthy();
  });

  it.each([
    ["Escape", () => pressKey("Escape")],
    ["a click outside", clickOutside],
    ["its own button", () => settle(() => closeButton()?.click())],
  ])("gives the keyboard back after %s", async (_how, close) => {
    await open();
    await close();
    await expectClosed();
    expect(document.activeElement?.id).toBe("opener");
  });

  it("gives it to what is left beside an opener that is gone", async () => {
    await open();
    await page.show(<Page dialog={show} removed />);
    await pressKey("Escape");
    await expectClosed();
    expect(document.activeElement?.id).toBe("next");
  });
});

it("ConfirmDialog gives it back after the confirmation too", async () => {
  await page.show(<Page dialog={dialogs.ConfirmDialog} removed={false} />);
  await openFrom(document.getElementById("opener")!);
  await settle(() => button("Confirm")?.click());
  await turn();
  expect(document.activeElement?.id).toBe("opener");
});

it("ConfirmDialog stays open while its order runs", async () => {
  const onClose = vi.fn();
  await page.show(
    <ConfirmDialog open isLoading onClose={onClose} onConfirm={nothing} title="t" message="m" />,
  );
  await pressKey("Escape");
  await clickOutside();
  expect(onClose).not.toHaveBeenCalled();
});

it("StatusPanel gives it back to the screenshot that was opened", async () => {
  const shot = { path: "a.png", filename: "a.png" };
  const state = {
    elapsedTime: 0,
    actionsCompleted: 0,
    successRate: 0,
    averageConfidence: 0,
    screenshots: { annotated: [shot], playwright: [] },
  } as unknown as ExecutionState;
  await page.show(<StatusPanel executionState={state} />);
  const opener = document.querySelector("button")!;
  for (const close of [
    () => pressKey("Escape"),
    clickOutside,
    () => settle(() => button("Close")?.click()),
  ]) {
    await openFrom(opener);
    await close();
    await turn();
    expect(dialog()).toBeNull();
    expect(document.activeElement).toBe(opener);
  }
});

it("a viewer inside a dialog gives it back to the picture there", async () => {
  await page.show(
    <ActionDetailModal
      isOpen
      onClose={nothing}
      action={anAction({ screenshot_reference: "/a.png" })}
    />,
  );
  await turn();
  const opener = button("View full size")!;
  opener.focus();
  await settle(() => opener.click());
  await turn();
  await settle(() => button("Close screenshot viewer")?.click());
  await turn();
  expect(document.activeElement).toBe(opener);
});

it("a dialog opened from a menu gives it back to the button of the menu", async () => {
  globalThis.ResizeObserver ??= class {
    observe() {}
    unobserve() {}
    disconnect() {}
  };
  await page.show(
    <GuiAutomationHeader
      config={null}
      configLoaded={false}
      onLoadConfiguration={nothing}
      onLoadLastConfiguration={() => Promise.resolve()}
    />,
  );
  const opener = document.querySelector<HTMLElement>("[data-tutorial-id]")!;
  opener.focus();
  await pressKey("Enter");
  await turn();
  const item = [...document.querySelectorAll<HTMLElement>('[role="menuitem"]')].at(-1)!;
  item.focus();
  await settle(() => item.click());
  await turn();
  expect(dialog()?.contains(document.activeElement)).toBe(true);
  await pressKey("Escape");
  await turn();
  expect(dialog()).toBeNull();
  expect(document.activeElement).toBe(opener);
});
