// @vitest-environment jsdom
/**
 * The inspector's Actions tab, rendered: each param field enables its buttons
 * only when its text makes a usable param, and a click sends what
 * `paramsFor()` builds to `onExecuteAction`.
 *
 * `ActionExecutorView.test.ts` tests `availableActionsFor`, `paramsFor` and the
 * parsers as pure functions. The button gate in `renderActionButton` is a
 * separate predicate, and this file is what covers it and the click path.
 */

import { act, createElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import servedActions from "@/lib/ui-bridge/servedActions.0.46.json";
import { ActionExecutorView } from "./ActionExecutorView";
import type { UIBridgeElement } from "./inspector-types";

let container: HTMLDivElement;
let root: Root;

const element = (type: string, actions: string[]): UIBridgeElement => ({
  id: "el-1",
  tagName: type === "button" ? "BUTTON" : "INPUT",
  type,
  bounds: { x: 0, y: 0, width: 100, height: 20 },
  visible: true,
  enabled: true,
  focused: false,
  actions,
});

type OnExecute = (id: string, action: string, params?: Record<string, unknown>) => Promise<unknown>;

function render(el: UIBridgeElement, onExecuteAction: OnExecute, disabled?: boolean) {
  act(() => {
    root.render(createElement(ActionExecutorView, { element: el, onExecuteAction, disabled }));
  });
}

function button(label: string): HTMLButtonElement {
  const found = [...container.querySelectorAll("button")].find(
    (b) => b.textContent?.trim() === label,
  );
  if (!found) throw new Error(`no button labelled ${label}`);
  return found;
}

function field(placeholder: string): HTMLInputElement {
  const found = [...container.querySelectorAll("input")].find((i) => i.placeholder === placeholder);
  if (!found) throw new Error(`no field with placeholder ${placeholder}`);
  return found;
}

/** Type into a React-controlled input: set the native value, then fire input. */
function typeInto(input: HTMLInputElement, text: string) {
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
  act(() => {
    setter.call(input, text);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

async function click(b: HTMLButtonElement) {
  await act(async () => {
    b.click();
  });
}

const KEYS_PLACEHOLDER = "e.g. ctrl+a Backspace Enter";
const JSON_PLACEHOLDER = 'e.g. {"direction":"down","amount":300}';

beforeEach(() => {
  container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
});

afterEach(() => {
  act(() => root.unmount());
  container.remove();
});

describe("the Actions tab, rendered", () => {
  it("sends a no-param verb with {} on click", async () => {
    const onExecuteAction = vi.fn<OnExecute>().mockResolvedValue(undefined);
    render(element("button", servedActions.autoRegisteredButton), onExecuteAction);

    const hoverClick = button("Hover Click");
    expect(hoverClick.disabled).toBe(false);
    await click(hoverClick);

    expect(onExecuteAction).toHaveBeenCalledWith("el-1", "hoverClick", {});
  });

  it("keeps Send Keys disabled until the field holds a key, then sends the key list", async () => {
    const onExecuteAction = vi.fn<OnExecute>().mockResolvedValue(undefined);
    render(element("input", servedActions.autoRegisteredTextInput), onExecuteAction);

    const sendKeys = button("Send Keys");
    expect(sendKeys.disabled).toBe(true);

    typeInto(field(KEYS_PLACEHOLDER), "   ");
    expect(button("Send Keys").disabled).toBe(true);

    typeInto(field(KEYS_PLACEHOLDER), " Backspace  Enter ");
    expect(button("Send Keys").disabled).toBe(false);
    await click(button("Send Keys"));

    expect(onExecuteAction).toHaveBeenCalledWith("el-1", "sendKeys", {
      keys: ["Backspace", "Enter"],
    });
  });

  it("keeps the JSON verbs disabled until the field parses to an object, then sends it verbatim", async () => {
    const onExecuteAction = vi.fn<OnExecute>().mockResolvedValue(undefined);
    render(element("button", servedActions.autoRegisteredButton), onExecuteAction);

    expect(button("Scroll").disabled).toBe(true);
    expect(button("Drag").disabled).toBe(true);

    for (const notAnObject of ["{", "[1,2]", "42", "null"]) {
      typeInto(field(JSON_PLACEHOLDER), notAnObject);
      expect(button("Scroll").disabled, notAnObject).toBe(true);
      expect(button("Drag").disabled, notAnObject).toBe(true);
    }

    typeInto(field(JSON_PLACEHOLDER), '{"direction":"down","amount":300}');
    expect(button("Scroll").disabled).toBe(false);
    expect(button("Drag").disabled).toBe(false);
    await click(button("Scroll"));

    expect(onExecuteAction).toHaveBeenCalledWith("el-1", "scroll", {
      direction: "down",
      amount: 300,
    });
  });

  it("offers no control for a verb the element does not advertise", () => {
    render(element("button", ["click"]), vi.fn<OnExecute>());
    const labels = [...container.querySelectorAll("button")].map((b) => b.textContent?.trim());
    expect(labels).toContain("Click");
    for (const absent of ["Hover Click", "Send Keys", "Scroll", "Drag"]) {
      expect(labels).not.toContain(absent);
    }
  });

  it("disables every action button and field when the panel passes disabled", async () => {
    const onExecuteAction = vi.fn<OnExecute>().mockResolvedValue(undefined);
    render(element("input", servedActions.autoRegisteredTextInput), onExecuteAction, true);

    typeInto(field(KEYS_PLACEHOLDER), "Enter");
    // Every action button: all buttons except the Advanced Options disclosure.
    const actionButtons = [...container.querySelectorAll("button")].filter(
      (b) => b.textContent?.trim() !== "Advanced Options",
    );
    const labels = actionButtons.map((b) => b.textContent?.trim());
    for (const expected of ["Click", "Hover Click", "Send Keys", "Set Value", "Type", "Scroll"]) {
      expect(labels).toContain(expected);
    }
    for (const b of actionButtons) expect(b.disabled, b.textContent ?? "").toBe(true);
    for (const input of container.querySelectorAll("input")) expect(input.disabled).toBe(true);

    await click(button("Hover Click"));
    expect(onExecuteAction).not.toHaveBeenCalled();
  });
});
