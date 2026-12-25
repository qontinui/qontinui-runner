/** Renders one part of the window into jsdom and acts on it as a person does, for the tests. */

import { act, type ReactNode } from "react";
import { createRoot } from "react-dom/client";
import { sessionOrgControlAttrs, type SessionOrgControlName } from "../sessionOrgControls";

export interface Shown {
  show: (what: ReactNode) => Promise<void>;
  /** What a person reads there, dialogs included. */
  text: () => string;
  /** The control with this name, for a list the one of this row. */
  control: (name: SessionOrgControlName, itemId?: string) => HTMLElement | null;
  /** Clicks on a control. Throws when it is not there. */
  press: (name: SessionOrgControlName, itemId?: string) => Promise<void>;
  leave: () => void;
}

/** Does this, if anything, and lets every answer that is ready arrive. */
export const settle = (what?: () => unknown) =>
  act(async () => {
    await what?.();
    for (let i = 0; i < 20; i++) await Promise.resolve();
  });

export function anEmptyWindow(): Shown {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  const container = document.createElement("div");
  document.body.appendChild(container);
  const root = createRoot(container);
  const control: Shown["control"] = (name, itemId) => {
    const id = sessionOrgControlAttrs(name, itemId)["data-ui-bridge-id"];
    return document.querySelector<HTMLElement>(`[data-ui-bridge-id="${id}"]`);
  };
  return {
    show: async (what) => {
      await settle(() => root.render(what));
    },
    text: () => (document.body.textContent ?? "").replace(/\s+/g, " ").trim(),
    control,
    press: async (name, itemId) => {
      const found = control(name, itemId);
      if (found === null) throw new Error(`there is no ${name}${itemId ? ` of ${itemId}` : ""}`);
      await settle(() => found.click());
    },
    leave: () => {
      act(() => root.unmount());
      container.remove();
    },
  };
}
