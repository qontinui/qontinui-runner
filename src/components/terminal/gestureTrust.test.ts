/**
 * A human source stands only on a person's gesture.
 *
 * The UI Bridge drives the runner UI with script-made events, which the
 * webview marks untrusted, so a click it synthesizes on an approve button
 * must not be recorded as the operator. Node's `Event` is untrusted like any
 * script-made one; a trusted gesture is recorded through `noteGesture`, since
 * no test can make the webview dispatch one.
 */

import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";

import {
  GESTURE_FRESH_MS,
  lastGesture,
  noteGesture,
  personMade,
  resetGesturesForTest,
  watchGestures,
} from "./gestureTrust";
import { declaredSource, takeSourceVerdict, terminalWriteArgs } from "./terminalWrite";

const bytes = new TextEncoder().encode("y\r");

afterEach(() => resetGesturesForTest());

describe("declaredSource", () => {
  it("keeps a human source on a person's recent gesture", () => {
    // Whole milliseconds: `(now + 10000) - now` can round above 10000 for a
    // fractional clock reading, and the edge below is exact.
    const now = Math.floor(performance.now());
    noteGesture(true, now);
    expect(declaredSource("keyboard", now)).toBe("keyboard");
    expect(declaredSource("operator_action", now + GESTURE_FRESH_MS)).toBe("operator_action");
  });

  it("declares ui_bridge_action after a script-made gesture", () => {
    const now = performance.now();
    noteGesture(false, now);
    expect(declaredSource("operator_action", now)).toBe("ui_bridge_action");
    expect(declaredSource("keyboard", now)).toBe("ui_bridge_action");
  });

  it("declares nothing with no gesture, or none recent enough", () => {
    const now = performance.now();
    expect(declaredSource("keyboard", now)).toBeUndefined();
    noteGesture(true, now);
    expect(declaredSource("keyboard", now + GESTURE_FRESH_MS + 1)).toBeUndefined();
  });

  it("never changes a source that is not a person's", () => {
    const now = performance.now();
    for (const trusted of [true, false]) {
      noteGesture(trusted, now);
      for (const source of ["auto_approve", "launch", "ui_bridge_action"] as const) {
        expect(declaredSource(source, now)).toBe(source);
      }
    }
  });
});

describe("terminalWriteArgs", () => {
  it("leaves source out when nothing may be declared", () => {
    expect(terminalWriteArgs("t1", bytes, "keyboard")).toEqual({
      terminalId: "t1",
      data: btoa("y\r"),
    });
  });

  it("carries the source the gesture lets stand", () => {
    noteGesture(true, performance.now());
    expect(terminalWriteArgs("t1", bytes, "operator_action").source).toBe("operator_action");
    noteGesture(false, performance.now());
    expect(terminalWriteArgs("t1", bytes, "operator_action").source).toBe("ui_bridge_action");
  });
});

describe("takeSourceVerdict", () => {
  it("judges a word now, and a verdict taken earlier outlives a later gesture", () => {
    noteGesture(true, performance.now());
    const verdict = takeSourceVerdict("operator_action");
    expect(verdict).toEqual({ declared: "operator_action" });
    noteGesture(false, performance.now());
    expect(takeSourceVerdict(verdict)).toBe(verdict);
    expect(terminalWriteArgs("t1", bytes, verdict).source).toBe("operator_action");
  });

  it("keeps a script's verdict after a person's later gesture", () => {
    noteGesture(false, performance.now());
    const verdict = takeSourceVerdict("keyboard");
    noteGesture(true, performance.now());
    expect(terminalWriteArgs("t1", bytes, verdict).source).toBe("ui_bridge_action");
  });

  it("keeps declaring nothing when no gesture was behind the door", () => {
    const verdict = takeSourceVerdict("keyboard");
    noteGesture(true, performance.now());
    expect(terminalWriteArgs("t1", bytes, verdict)).not.toHaveProperty("source");
  });

  it("takes an automated word as it is", () => {
    noteGesture(true, performance.now());
    expect(takeSourceVerdict("launch")).toEqual({ declared: "launch" });
  });
});

describe("personMade", () => {
  type Marked = { __UI_BRIDGE_SDK_DISPATCH__?: { depth: number } };
  const sdk = globalThis as Marked;
  afterEach(() => {
    delete sdk.__UI_BRIDGE_SDK_DISPATCH__;
  });

  it("is a trusted event's, and never an untrusted one's", () => {
    expect(personMade(true)).toBe(true);
    expect(personMade(false)).toBe(false);
  });

  it("is not a trusted event the browser fired while the SDK dispatched", () => {
    sdk.__UI_BRIDGE_SDK_DISPATCH__ = { depth: 1 };
    expect(personMade(true)).toBe(false);
    sdk.__UI_BRIDGE_SDK_DISPATCH__ = { depth: 0 };
    expect(personMade(true)).toBe(true);
  });

  // The SDK does not export its own check, so `personMade` reads the counter
  // by name. If a release renamed it, the trusted events the browser fires for
  // the SDK (its clipboard paste) would read as a person's, and the two tests
  // above, which set the counter themselves, would still pass. This one reads the installed bundle instead.
  it("reads the counter the installed UI Bridge SDK keeps", () => {
    const entry = createRequire(import.meta.url).resolve("@qontinui/ui-bridge");
    const bundle = readFileSync(join(dirname(entry), "index.mjs"), "utf8");
    expect(bundle).toMatch(/\.__UI_BRIDGE_SDK_DISPATCH__ = \{ depth: 0 \}/);
    expect(bundle).toMatch(/\bs\.depth\+\+;/);
  });
});

describe("watchGestures", () => {
  it("records a script-made click, and ignores a pointer move", () => {
    const target = new EventTarget();
    watchGestures(target);
    target.dispatchEvent(new Event("pointermove"));
    expect(lastGesture()).toBe("none");
    target.dispatchEvent(new Event("click"));
    expect(lastGesture()).toBe("script");
    expect(declaredSource("operator_action")).toBe("ui_bridge_action");
  });

  it("a person's next gesture replaces a script's", () => {
    const target = new EventTarget();
    watchGestures(target);
    target.dispatchEvent(new Event("keydown"));
    expect(lastGesture()).toBe("script");
    noteGesture(true, performance.now());
    expect(lastGesture()).toBe("person");
  });
});
