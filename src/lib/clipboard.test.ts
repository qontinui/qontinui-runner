import { beforeEach, expect, it, vi } from "vitest";

const { invoke } = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

const { readClipboard, writeClipboard } = await import("./clipboard");

/** The runner: it carries out one clipboard command after the other. */
let clipboard: string;
beforeEach(() => {
  clipboard = "old";
  let before: Promise<unknown> = Promise.resolve();
  invoke.mockReset().mockImplementation((_: string, args?: { text: string }) => {
    const answer = before.then(() => (args ? void (clipboard = args.text) : clipboard));
    before = answer;
    return answer;
  });
});

it("asks for a copy and a paste at once and in order, so the runner keeps the order", async () => {
  const copied = [writeClipboard("first"), writeClipboard("new")];
  const pasted = readClipboard();
  // All of them before any is answered: a page that waited could only bring the
  // paste later, or the older text once it gave up waiting.
  expect(invoke.mock.calls).toEqual([
    ["clipboard_write_text", { text: "first" }],
    ["clipboard_write_text", { text: "new" }],
    ["clipboard_read_text"],
  ]);
  expect(await pasted).toBe("new");
  expect(await Promise.all(copied)).toEqual([true, true]);
});

it("pastes after a copy that failed", async () => {
  vi.spyOn(console, "error").mockImplementation(() => {});
  invoke.mockRejectedValueOnce(new Error("no clipboard"));
  const copied = writeClipboard("new");
  expect(await readClipboard()).toBe("old");
  expect(await copied).toBe(false);
});
