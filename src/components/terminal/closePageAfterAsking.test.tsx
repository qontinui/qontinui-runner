// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

import { ConfirmActionHost } from "@/components/ui/confirmAction";
import { instanceStorage } from "@/lib/instance-storage";
import { closePageAfterAsking } from "./closePageAfterAsking";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const byId = (id: string) =>
  document.querySelector<HTMLButtonElement>(`[data-ui-bridge-id="${id}"]`);
const PAGE = { id: "p1", name: "Shop" };
const ENDS = "Files on your disk stay. This cannot be undone.";

describe("closing a terminal page", () => {
  let root: Root;
  const close = vi.fn(async () => {});
  const report = vi.fn();
  /** What the runner answers, by command; an Error is thrown. */
  let answers: Record<string, unknown>;

  /** `n` terminals on the page, the first `remote` of them on another computer. */
  const terminals = (n: number, remote: number | null = 0) => {
    const list = Array.from({ length: n }, (_, i) => ({ id: `t${i}`, pageId: "p1" }));
    answers.terminal_list = {
      success: true,
      data: { terminals: [...list, { id: "x", pageId: "p2" }] },
    };
    answers.terminal_remote_identities =
      remote === null
        ? { success: false }
        : {
            success: true,
            data: Object.fromEntries([
              ["x", { deviceId: "d" }],
              ...list.slice(0, remote).map((t) => [t.id, { deviceId: "d" }]),
            ]),
          };
  };
  const save = (name: string, value: unknown) => instanceStorage.setJSON(`page:p1:${name}`, value);

  beforeEach(async () => {
    localStorage.clear();
    close.mockReset();
    close.mockResolvedValue(undefined);
    report.mockReset();
    answers = {};
    terminals(0);
    vi.spyOn(console, "error").mockImplementation(() => {});
    invoke.mockImplementation(async (command: string) => {
      const answer = answers[command] ?? null;
      if (answer instanceof Error) throw answer;
      return answer;
    });
    root = createRoot(document.body.appendChild(document.createElement("div")));
    await act(async () => root.render(<ConfirmActionHost />));
  });
  afterEach(async () => {
    await act(async () => byId("confirm-action.cancel")?.click());
    await act(async () => root.unmount());
    document.body.replaceChildren();
    localStorage.clear();
    vi.restoreAllMocks();
  });

  const press = () => act(async () => void closePageAfterAsking(PAGE, close, report));
  const question = () => byId("confirm-action")?.textContent ?? null;

  it.each([
    [1, 0, "The terminal on it is closed, and what runs in it ends."],
    [2, 0, "The 2 terminals on it are closed, and what runs in them ends."],
    [1, 1, "The terminal on it is disconnected here, and goes on running on the other computer."],
    [
      2,
      2,
      "The 2 terminals on it are disconnected here, and go on running on the other computers.",
    ],
    [
      3,
      1,
      "2 terminals on it are closed, and what runs in them ends. 1 more is only disconnected here, and goes on running on the other computer.",
    ],
    [
      3,
      2,
      "1 terminal on it is closed, and what runs in it ends. 2 more are only disconnected here, and go on running on the other computers.",
    ],
    [
      2,
      null,
      "The 2 terminals on it are closed, and what runs in them ends. Those that run on another computer are only disconnected here.",
    ],
  ])("%i terminals, %s of them remote", async (n, remote, sentence) => {
    terminals(n, remote);
    await press();
    expect(question()).toContain('Close the page "Shop"?');
    expect(question()).toContain(`${sentence} ${ENDS}`);
  });

  it("closes only after the answer", async () => {
    terminals(1);
    await press();
    expect(close).not.toHaveBeenCalled();
    await act(async () => byId("confirm-action.cancel")?.click());
    expect(close).not.toHaveBeenCalled();
    await press();
    await act(async () => byId("confirm-action.confirm")?.click());
    expect(close).toHaveBeenCalledExactlyOnceWith("p1");
    expect(report).not.toHaveBeenCalled();
  });

  it("names what was saved on a page without terminals", async () => {
    save("qontinui-workspaces", [{}, {}, {}]);
    save("zone-labels-quad", { 0: "Build" });
    save("zone-notes-quad", { 1: "look here" });
    await press();
    expect(question()).toContain(
      `Its 3 saved workspaces, zone names and notes are deleted. ${ENDS}`,
    );
    expect(close).not.toHaveBeenCalled();
  });

  it.each([
    ["qontinui-workspaces", [{}], "Its saved workspace is deleted."],
    ["zone-pinned-quad", [2], "Its pinned zones are deleted."],
  ])("names a saved %s alone", async (name, value, sentence) => {
    save(name, value);
    await press();
    expect(question()).toContain(`${sentence} ${ENDS}`);
  });

  it("names zone profiles, which belong to the page", async () => {
    answers.setting_get = { Review: {} };
    await press();
    expect(question()).toContain(`Its 1 zone profile can no longer be opened. ${ENDS}`);
  });

  it("does not claim to know zone profiles it could not read", async () => {
    answers.setting_get = new Error("no database");
    await press();
    expect(question()).toContain("whether there are any could not be read.");
  });

  it("closes without a question when nothing is on the page or saved on it", async () => {
    // What the page writes by itself, and another page's workspaces.
    save("zone-labels-quad", {});
    save("zone-notes-quad", { 0: "" });
    save("zone-pinned-quad", []);
    save("qontinui-workspaces", []);
    save("zone-prompt-tabs", ["t1"]);
    instanceStorage.setJSON("page:p2:qontinui-workspaces", [{}]);
    await press();
    expect(byId("confirm-action")).toBeNull();
    expect(close).toHaveBeenCalledExactlyOnceWith("p1");
  });

  it("keeps the page and says so when its terminals cannot be listed", async () => {
    answers.terminal_list = { success: false, message: "busy" };
    await press();
    expect(byId("confirm-action")).toBeNull();
    expect(close).not.toHaveBeenCalled();
    expect(report).toHaveBeenCalledExactlyOnceWith(
      'The page "Shop" was not closed: its terminals could not be listed: busy',
    );
  });

  it("says why the page was not closed", async () => {
    close.mockRejectedValue(new Error("its terminal was not closed: it does not answer"));
    await press();
    expect(report).toHaveBeenCalledExactlyOnceWith(
      'The page "Shop" was not closed: its terminal was not closed: it does not answer',
    );
  });
});
