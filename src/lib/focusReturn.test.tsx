// @vitest-environment jsdom
/** Every dialog gives the keyboard back to who had it, however it is closed. */

import { useState, type ComponentProps, type ReactNode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import ActionDetailModal from "@/components/ActionDetailModal";
import { NewRunDialog } from "@/components/active-dashboard/NewRunDialog";
import { ShortcutsModal } from "@/components/active-dashboard/ShortcutsModal";
import { StatusPanel } from "@/components/active-dashboard/StatusPanel";
import type { ExecutionState } from "@/components/active-dashboard/types";
import { DomDiffModal } from "@/components/dom-captures/DomDiffModal";
import { GuiAutomationHeader } from "@/components/gui-automation/GuiAutomationHeader";
import ImageDetailModal from "@/components/ImageDetailModal";
import { RAGProjectModal } from "@/components/RAGProjectModal";
import { anEmptyWindow, settle, type Shown } from "@/components/terminal/closing/dom.testkit";
import { ResumeLiveDialog } from "@/components/terminal/ResumeLiveDialog";
import type { LiveClaudeSession } from "@/components/terminal/liveClaudeSessions";
import { SessionCloseDialog } from "@/components/terminal/SessionCloseDialog";
import { SessionGroupSuggestionsDialog } from "@/components/terminal/SessionGroupSuggestionsDialog";
import { ExplorationConfigDialog } from "@/components/ui-bridge/ExplorationConfigDialog";
import { ImageViewerModal } from "@/components/ui-bridge/ImageViewerModal";
import { BatchDeleteDialog } from "@/components/ui/BatchDeleteDialog";
import { ConfirmDialog } from "@/components/ui/ConfirmDialog";
import { CanvasWidget } from "@/components/widgets/canvas/CanvasWidget";
import type { CanvasPanel } from "@/components/widgets/canvas/types";

vi.mock("@/lib/runner-api", () => ({
  getApiBase: () => "http://runner",
  tracedFetch: () => Promise.reject(new Error("no runner here")),
}));
vi.mock("@tauri-apps/api/event", () => ({ listen: () => Promise.resolve(() => {}) }));
vi.mock("@/contexts/ActiveRunsContext", () => ({
  useActiveRuns: () => ({ guiLockHolderId: null, refresh: () => Promise.resolve() }),
}));

interface Dialog {
  isOpen: boolean;
  onClose: () => void;
}
const nothing = () => {};
const noResults = () => Promise.resolve([]);
const aHolder = {
  sessionId: "9b40e22d",
  name: "maxim",
  pid: 1,
  account: null,
  workingDir: "/work",
  status: "busy",
  kind: "interactive",
  startedAt: 1,
  updatedAt: 2,
  runnerManaged: true,
  resumeCommand: null,
  terminalId: "pane",
  pageId: "page",
} as unknown as LiveClaudeSession;
const resumeLive = (onClose: () => void, onGoToPane: () => void) => (
  <ResumeLiveDialog
    prompt={{
      kind: "live",
      claudeSessionId: "9b40e22d",
      conversationName: "maxim",
      holders: [aHolder],
      canFork: true,
    }}
    onGoToPane={onGoToPane}
    onFork={onClose}
    onResumeAnyway={onClose}
    onCancel={onClose}
  />
);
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
  BatchDeleteDialog: ({ isOpen, onClose }) => (
    <BatchDeleteDialog
      open={isOpen}
      onClose={onClose}
      onConfirm={onClose}
      title="Delete"
      itemType="step"
      itemNames={["a"]}
    />
  ),
  NewRunDialog: ({ isOpen, onClose }) => <NewRunDialog open={isOpen} onClose={onClose} />,
  ShortcutsModal: (dialog) => <ShortcutsModal {...dialog} />,
  ResumeLiveDialog: ({ isOpen, onClose }) => isOpen && resumeLive(onClose, onClose),
  SessionCloseDialog: ({ isOpen, onClose }) =>
    isOpen && (
      <SessionCloseDialog
        heading="Close 1 session"
        targets={[]}
        onClose={noResults}
        onForceClose={noResults}
        onDismiss={onClose}
      />
    ),
  SessionGroupSuggestionsDialog: ({ isOpen, onClose }) => (
    <SessionGroupSuggestionsDialog
      open={isOpen}
      suggestions={[]}
      onApply={nothing}
      onClose={onClose}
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
const closeButton = () =>
  ["Close", "Close modal", "Close shortcuts modal", "Close suggested groups", "Cancel"]
    .map(button)
    .find((found) => found !== undefined);
const pressKey = (key: string) =>
  settle(() =>
    document.activeElement?.dispatchEvent(new KeyboardEvent("keydown", { key, bubbles: true })),
  );
const clickOutside = () =>
  settle(() => {
    const at = dialog()?.previousElementSibling ?? document.body;
    at.dispatchEvent(new MouseEvent("pointerdown", { bubbles: true }));
  });

globalThis.ResizeObserver ??= class {
  observe() {}
  unobserve() {}
  disconnect() {}
};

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
  await turn();
  await pressKey("Escape");
  await clickOutside();
  expect(onClose).not.toHaveBeenCalled();
});

it("BatchDeleteDialog stays open while it deletes", async () => {
  const onClose = vi.fn();
  await page.show(
    <BatchDeleteDialog
      open
      isDeleting
      onClose={onClose}
      onConfirm={nothing}
      title="t"
      itemType="step"
      itemNames={[]}
    />,
  );
  await turn();
  await pressKey("Escape");
  await clickOutside();
  expect(onClose).not.toHaveBeenCalled();
});

it("SessionCloseDialog stays open while it closes sessions", async () => {
  const onDismiss = vi.fn();
  await page.show(
    <SessionCloseDialog
      heading="Close 1 session"
      targets={[
        {
          sessionId: "a",
          title: "a",
          activity: "idle-at-prompt",
          activityWord: "Idle",
          closable: true,
        },
      ]}
      onClose={() => new Promise(nothing)}
      onForceClose={noResults}
      onDismiss={onDismiss}
    />,
  );
  await turn();
  await settle(() => button("Close 1")?.click());
  await pressKey("Escape");
  await clickOutside();
  expect(onDismiss).not.toHaveBeenCalled();
});

it("ResumeLiveDialog leaves it with the pane it went to", async () => {
  const goToPane = (onClose: () => void) => () => {
    onClose();
    queueMicrotask(() => document.getElementById("next")?.focus());
  };
  await page.show(
    <Page
      dialog={({ isOpen, onClose }) => isOpen && resumeLive(onClose, goToPane(onClose))}
      removed={false}
    />,
  );
  await openFrom(document.getElementById("opener")!);
  await settle(() => button("Go to the existing pane")?.click());
  await turn();
  expect(dialog()).toBeNull();
  expect(document.activeElement?.id).toBe("next");
});

/** Opens the dialog from this button and closes it in every way. */
async function expectGivesBackTo(opener: HTMLElement) {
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
}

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
  await expectGivesBackTo(document.querySelector("button")!);
});

it("CanvasWidget gives it back to the panel that was made large", async () => {
  const panel = {
    panel_id: "p",
    component: "Markdown",
    title: "Notes",
    data: { content: "text" },
  } as unknown as CanvasPanel;
  const data = { panels: [panel], panelCount: 1, isLoading: false, error: null };
  await page.show(<CanvasWidget isActive isSummary={false} status="completed" data={data} />);
  await expectGivesBackTo(document.querySelector<HTMLElement>('[title="Maximize panel"]')!);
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
