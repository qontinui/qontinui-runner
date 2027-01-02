// @vitest-environment jsdom
/** What script does while a person's own event is still being handled. */
import { afterEach, expect, it } from "vitest";

import { personKey } from "@/lib/__test-helpers__/person-event";
import { lastGesture } from "./gestureTrust";

const button = document.body.appendChild(document.createElement("button"));
let during: (() => void) | null = null;
button.addEventListener("keydown", () => {
  const run = during;
  during = null;
  run?.();
});
afterEach(() => {
  during = null;
});

it("a click is the person's, as a menu makes one of Enter", () => {
  during = () => button.click();
  personKey(button, "Enter");
  expect(lastGesture()).toBe("person");
});

it.each(["keydown", "keyup", "paste", "pointerdown"])("a %s stays script", (type) => {
  during = () => void button.dispatchEvent(new Event(type, { bubbles: true }));
  personKey(button, "Enter");
  expect(lastGesture()).toBe("script");
});

it("a click after it is script", () => {
  personKey(button, "Enter");
  button.click();
  expect(lastGesture()).toBe("script");
});
