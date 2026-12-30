// @vitest-environment jsdom
import { memo, useEffect, useMemo } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { createSharedPoll, useSharedPoll, type SharedPoll } from "../sharedPoll";
import { usePageRegistry, type PageRegistry } from "./usePageRegistry";

type Value = { page: string; answers: string };

// No `act`, and real timers: `act` flushes every update by itself, which hides
// the run of commits these tests are about.
const pause = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

let root: Root;
let errors: string[];
const thrown = (e: unknown) => void errors.push(String(e));
// React throws it wherever the update was asked for: in an effect, which the
// root reports, or in the poll's own timer, which only the process does.
let outerListeners: NodeJS.UncaughtExceptionListener[];

beforeEach(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = false;
  errors = [];
  outerListeners = process.listeners("uncaughtException");
  process.removeAllListeners("uncaughtException");
  process.on("uncaughtException", thrown);
  root = createRoot(document.createElement("div"), { onUncaughtError: thrown });
});

afterEach(async () => {
  root.unmount();
  await pause(10);
  process.removeListener("uncaughtException", thrown);
  for (const listener of outerListeners) process.on("uncaughtException", listener);
});

const Page = memo(function Page({
  id,
  polls,
  register,
}: {
  id: string;
  polls: readonly [SharedPoll<number>, SharedPoll<number>];
  register: PageRegistry<Value>["register"];
}) {
  const a = useSharedPoll(polls[0]);
  const b = useSharedPoll(polls[1]);
  const value = useMemo(() => ({ page: id, answers: `${a}/${b}` }), [id, a, b]);
  useEffect(() => {
    register(id, value);
    return () => register(id, null);
  }, [register, id, value]);
  return null;
});

function setUp() {
  const poll = () => {
    let n = 0;
    return createSharedPoll<number>({ initial: 0, periodMs: 1e6, read: async () => ++n });
  };
  const polls = [poll(), poll()] as const;
  const onRender = vi.fn();
  const seen: { registry?: PageRegistry<Value> } = {};
  function Provider({ pages, active }: { pages: number; active: string }) {
    const registry = usePageRegistry<Value>(active);
    onRender();
    useEffect(() => {
      seen.registry = registry;
    });
    return Array.from({ length: pages }, (_, i) => (
      <Page key={i} id={`p${i}`} polls={polls} register={registry.register} />
    ));
  }
  return { polls, onRender, seen, Provider };
}

describe("usePageRegistry", () => {
  it("survives every page answering two polls in a row", async () => {
    const { polls, seen, Provider } = setUp();
    root.render(<Provider pages={60} active="p0" />);
    const everyPageRead = (answers: string) =>
      vi.waitFor(
        () => {
          expect(errors).toEqual([]);
          for (let i = 0; i < 60; i++) {
            expect(seen.registry?.getPage(`p${i}`)?.answers).toBe(answers);
          }
        },
        { timeout: 10_000 },
      );
    await everyPageRead("1/1");
    for (const poll of polls) poll.refresh();
    await everyPageRead("2/2");

    expect(seen.registry?.activeValue).toEqual({ page: "p0", answers: "2/2" });
  }, 25_000);

  it("renders for the active page only, and follows a switch and a removal", async () => {
    const { onRender, seen, Provider } = setUp();
    root.render(<Provider pages={3} active="p0" />);
    await pause(100);

    onRender.mockClear();
    seen.registry?.register("p2", { page: "p2", answers: "new" });
    await pause(20);
    expect(onRender).not.toHaveBeenCalled();

    root.render(<Provider pages={3} active="p2" />);
    await pause(20);
    expect(seen.registry?.activeValue).toEqual({ page: "p2", answers: "new" });

    root.render(<Provider pages={2} active="p2" />);
    await pause(20);
    expect(seen.registry?.activeValue).toBeNull();
    expect(seen.registry?.getPage("p2")).toBeNull();
  });
});
