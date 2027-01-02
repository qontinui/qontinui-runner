// @vitest-environment jsdom
/**
 * The defect this module exists for: `if (!confirm(...)) return;` acted before
 * the user had answered, because the dialog plugin's `confirm` is async. So the
 * first test is about TIME: nothing may happen while the question is open.
 */

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const systemConfirm = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/plugin-dialog", () => ({ confirm: systemConfirm }));

import { ConfirmActionHost, confirmAction } from "./confirmAction";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const byId = (id: string) =>
  document.querySelector<HTMLButtonElement>(`[data-ui-bridge-id="${id}"]`);

const ask = (title: string) => ({
  title,
  message: "12 screenshots are deleted. Your projects are not touched.",
  confirmText: "Delete all",
});

describe("confirmAction", () => {
  let root: Root;
  let container: HTMLDivElement;

  beforeEach(async () => {
    systemConfirm.mockReset();
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
    await act(async () => root.render(<ConfirmActionHost />));
  });
  afterEach(async () => {
    await act(async () => root.unmount());
    container.remove();
  });

  /** The shape all call sites have. */
  async function guarded(act_: () => void): Promise<void> {
    if (!(await confirmAction(ask("Delete all?")))) return;
    act_();
  }

  it("does nothing while the question is open, and acts after the user says yes", async () => {
    const deleteAll = vi.fn();
    let done: Promise<void> = Promise.resolve();
    await act(async () => {
      done = guarded(deleteAll);
      await new Promise((r) => setTimeout(r, 50));
    });
    expect(byId("confirm-action")).not.toBeNull();
    expect(deleteAll).not.toHaveBeenCalled();

    await act(async () => byId("confirm-action.confirm")?.click());
    await done;
    expect(deleteAll).toHaveBeenCalledTimes(1);
    expect(byId("confirm-action")).toBeNull();
  });

  it.each([
    ["Cancel", () => byId("confirm-action.cancel")?.click()],
    ["Escape", () => window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }))],
  ])("does nothing after %s", async (_name, refuse) => {
    const deleteAll = vi.fn();
    let done: Promise<void> = Promise.resolve();
    await act(async () => {
      done = guarded(deleteAll);
    });
    await act(async () => refuse());
    await done;
    expect(deleteAll).not.toHaveBeenCalled();
    expect(byId("confirm-action")).toBeNull();
  });

  it("shows its title, its sentence and its button", async () => {
    await act(async () => void confirmAction(ask("Delete all?")));
    const dialog = byId("confirm-action");
    expect(dialog?.querySelector("h3")?.textContent).toBe("Delete all?");
    expect(dialog?.textContent).toContain(ask("").message);
    expect(byId("confirm-action.confirm")?.textContent).toBe("Delete all");
    await act(async () => byId("confirm-action.cancel")?.click());
  });

  it("keeps Escape from the panel behind it, and gives the keyboard back", async () => {
    const behind = document.createElement("button");
    container.after(behind);
    behind.focus();
    const closePanel = vi.fn();
    const page = document.body;
    page.addEventListener("keydown", closePanel);
    await act(async () => void confirmAction(ask("Delete all?")));
    await act(async () =>
      document.activeElement?.dispatchEvent(
        new KeyboardEvent("keydown", { key: "Escape", bubbles: true }),
      ),
    );
    page.removeEventListener("keydown", closePanel);
    expect(byId("confirm-action")).toBeNull();
    expect(closePanel).not.toHaveBeenCalled();
    expect(document.activeElement).toBe(behind);
    behind.remove();
  });

  it("puts the keyboard on Cancel", async () => {
    await act(async () => void confirmAction(ask("Delete all?")));
    expect(document.activeElement).toBe(byId("confirm-action.cancel"));
    await act(async () => byId("confirm-action.cancel")?.click());
  });

  it("asks two questions one after the other", async () => {
    const answers: string[] = [];
    await act(async () => {
      void confirmAction(ask("first?")).then((yes) => answers.push(`first ${yes}`));
      void confirmAction(ask("second?")).then((yes) => answers.push(`second ${yes}`));
    });
    expect(byId("confirm-action")?.textContent).toContain("first?");
    await act(async () => byId("confirm-action.confirm")?.click());
    expect(byId("confirm-action")?.textContent).toContain("second?");
    expect(document.activeElement).toBe(byId("confirm-action.cancel"));
    await act(async () => byId("confirm-action.cancel")?.click());
    expect(answers).toEqual(["first true", "second false"]);
  });

  it("asks with the system dialog in a window that has no host", async () => {
    await act(async () => root.render(null));
    systemConfirm.mockResolvedValue(false);
    expect(await confirmAction(ask("Delete all?"))).toBe(false);
    expect(systemConfirm).toHaveBeenCalledExactlyOnceWith(
      ask("").message,
      expect.objectContaining({ title: "Delete all?", okLabel: "Delete all" }),
    );
  });
});
