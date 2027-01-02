// @vitest-environment jsdom
/** A read that is repeated only while somebody can see it, and that never turns a failure into an answer. */

import { useRef } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { anEmptyWindow, settle, type Shown } from "./dom.testkit";
import { createReadStore, useReadWhileSeen, type ReadStore } from "./readStore";

const MINUTE = 60_000;

beforeEach(() => void vi.useFakeTimers());
afterEach(() => vi.useRealTimers());

describe("one read", () => {
  const answers = vi.fn<() => Promise<number>>();
  const failing = () => Promise.reject(new Error("HTTP 503"));
  const aStore = (goodForMs = 2 * MINUTE) =>
    createReadStore({ read: answers, everyMs: MINUTE, goodForMs });

  beforeEach(() => void answers.mockReset());

  it("that fails is unread once it has failed for long enough, and never a value", async () => {
    answers.mockImplementation(failing);
    const store = aStore();
    expect(store.state()).toEqual({ kind: "reading" });
    expect(await store.read()).toBeNull();
    expect(store.state()).toEqual({ kind: "reading" });
    vi.advanceTimersByTime(2 * MINUTE);
    expect(await store.read()).toBeNull();
    expect(store.state()).toEqual({ kind: "unread" });
  });

  it("keeps the last good answer for a while, and not for longer", async () => {
    answers.mockResolvedValueOnce(7).mockImplementation(failing);
    const store = aStore();
    expect(await store.read()).toBe(7);
    vi.advanceTimersByTime(MINUTE);
    // Whoever asks now is told that this read failed.
    expect(await store.read()).toBeNull();
    expect(store.state()).toEqual({ kind: "read", value: 7 });
    vi.advanceTimersByTime(MINUTE);
    await store.read();
    expect(store.state()).toEqual({ kind: "unread" });
  });

  it("is made again only when the last one is old enough", async () => {
    answers.mockResolvedValue(7);
    const store = aStore();
    store.look();
    await settle();
    vi.advanceTimersByTime(MINUTE - 1);
    store.look();
    expect(answers).toHaveBeenCalledTimes(1);
    vi.advanceTimersByTime(1);
    store.look();
    expect(answers).toHaveBeenCalledTimes(2);
  });

  it("is joined by who asks while it runs", async () => {
    let answer: (value: number) => void = () => {};
    answers.mockImplementation(() => new Promise((resolve) => (answer = resolve)));
    const store = aStore();
    const both = Promise.all([store.read(), store.read()]);
    answer(7);
    expect(await both).toEqual([7, 7]);
    expect(answers).toHaveBeenCalledTimes(1);
  });

  it("is no news when it says the same again", async () => {
    answers.mockResolvedValueOnce(7).mockResolvedValueOnce(7).mockResolvedValueOnce(8);
    const store = aStore();
    const heard = vi.fn();
    store.subscribe(heard);
    await store.read();
    await store.read();
    expect(heard).toHaveBeenCalledTimes(1);
    await store.read();
    expect(heard).toHaveBeenCalledTimes(2);
  });
});

describe("reading while somebody can see it", () => {
  const look = vi.fn();
  const stores: Pick<ReadStore<unknown>, "look">[] = [{ look }];
  let onScreen = true;
  let page: Shown;

  function Surface() {
    const root = useRef<HTMLDivElement>(null);
    useReadWhileSeen(root, stores);
    const measured = (el: HTMLDivElement | null) => {
      root.current = el;
      if (el !== null) el.checkVisibility = () => onScreen;
    };
    return <div ref={measured} />;
  }
  const windowIs = (state: DocumentVisibilityState) =>
    vi.spyOn(document, "visibilityState", "get").mockReturnValue(state);

  beforeEach(() => {
    look.mockClear();
    onScreen = true;
    page = anEmptyWindow();
  });
  afterEach(() => {
    page.leave();
    vi.restoreAllMocks();
  });

  it("starts at once, goes on, and ends with the surface", async () => {
    await page.show(<Surface />);
    expect(look).toHaveBeenCalledTimes(1);
    vi.advanceTimersByTime(10_000);
    expect(look).toHaveBeenCalledTimes(3);
    await page.show(null);
    vi.advanceTimersByTime(MINUTE);
    expect(look).toHaveBeenCalledTimes(3);
  });

  it("stops on another tab of the app, and comes back with it", async () => {
    onScreen = false;
    await page.show(<Surface />);
    vi.advanceTimersByTime(MINUTE);
    expect(look).not.toHaveBeenCalled();
    onScreen = true;
    vi.advanceTimersByTime(5_000);
    expect(look).toHaveBeenCalledTimes(1);
  });

  it("stops in a hidden window, and reads as soon as it is shown", async () => {
    windowIs("hidden");
    await page.show(<Surface />);
    vi.advanceTimersByTime(MINUTE);
    expect(look).not.toHaveBeenCalled();
    windowIs("visible");
    document.dispatchEvent(new Event("visibilitychange"));
    expect(look).toHaveBeenCalledTimes(1);
  });
});
