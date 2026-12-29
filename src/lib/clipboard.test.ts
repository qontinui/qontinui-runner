import { beforeEach, expect, it, vi } from "vitest";

const { invoke } = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

const { readClipboard, writeClipboard } = await import("./clipboard");

/** The runner's clipboard: a longer text takes longer to get there. */
let clipboard: string;
beforeEach(() => {
  clipboard = "old";
  invoke.mockImplementation(async (cmd: string, args?: { text: string }) => {
    if (!args) return clipboard;
    await new Promise((resolve) => setTimeout(resolve, args.text.length));
    clipboard = args.text;
  });
});

it("pastes what was copied last, however long the copies take", async () => {
  const copied = [writeClipboard("a longer text"), writeClipboard("new")];
  expect(await readClipboard()).toBe("new");
  expect(await Promise.all(copied)).toEqual([true, true]);
  expect(clipboard).toBe("new");
});

it("pastes after a copy that failed", async () => {
  vi.spyOn(console, "error").mockImplementation(() => {});
  invoke.mockRejectedValueOnce(new Error("no clipboard"));
  const copied = writeClipboard("new");
  expect(await readClipboard()).toBe("old");
  expect(await copied).toBe(false);
});
