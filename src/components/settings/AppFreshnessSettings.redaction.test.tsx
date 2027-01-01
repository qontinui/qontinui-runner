// @vitest-environment jsdom
/**
 * Stored app commands can hold inline secrets, and the UI Bridge snapshot that
 * reads this page crosses the device relay. Every element that shows a command
 * must sit inside a `data-bridge-redact` boundary, which the SDK scrubs.
 */

import { act, createElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { RegisteredApp } from "./appFreshnessHelpers";

const fetchMock = vi.hoisted(() => vi.fn());
vi.mock("@/lib/traced-fetch", () => ({ tracedFetch: fetchMock }));
vi.mock("@/lib/runner-api", () => ({ getApiBase: () => "http://runner.test" }));

import { AppFreshnessSettings } from "./AppFreshnessSettings";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const BUILD = "API_KEY=hunter2 make";
const START = "API_KEY=hunter2 ./run";

let host: HTMLDivElement;
let root: Root;

beforeEach(() => {
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
});

afterEach(() => {
  act(() => root.unmount());
  host.remove();
});

async function mountWith(updateStrategy: string) {
  const app: RegisteredApp = {
    appId: "shop",
    repoRoot: "/srv/shop",
    displayName: "Shop",
    updateStrategy,
    buildCommand: BUILD,
    startCommand: START,
  };
  fetchMock.mockResolvedValue(new Response(JSON.stringify({ ok: true, apps: [app] })));
  await act(async () => {
    root.render(createElement(AppFreshnessSettings, { onLog: () => {} }));
  });
}

/** The elements that show a command themselves: an input's value, or own text. */
function elementsShowingACommand(): Element[] {
  return [...host.querySelectorAll("*")].filter((el) => {
    const ownText = [...el.childNodes]
      .filter((n) => n.nodeType === Node.TEXT_NODE)
      .map((n) => n.textContent)
      .join("");
    const value = el instanceof HTMLInputElement ? el.value : "";
    return (ownText + value).includes("hunter2");
  });
}

it.each(["pull_build", "pull_only"])(
  "redacts both stored commands from the snapshot under %s",
  async (strategy) => {
    await mountWith(strategy);

    const shown = elementsShowingACommand();
    expect(shown).toHaveLength(2);
    for (const el of shown) {
      expect(el.closest('[data-bridge-redact="true"]'), el.outerHTML).not.toBeNull();
    }
  },
);
