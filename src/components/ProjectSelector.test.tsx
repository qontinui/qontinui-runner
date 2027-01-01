// @vitest-environment jsdom
/**
 * `POST /rag/{id}/load` answers `loaded`: false when the runner could not read the
 * stored project. The selector follows it (plan
 * 2027-01-01-the-runners-rag-import-keeps-every-action-setting).
 */

import { act, createElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

let loaded = true;

vi.mock("@/lib/runner-api", () => ({
  getApiBase: () => "http://runner.test",
  tracedFetch: async (url: string) =>
    Response.json({
      success: true,
      data: url.endsWith("/rag/list")
        ? [{ project_id: "sign-in", project_name: "Sign In", exported_at: "2027-01-01T00:00:00Z" }]
        : { project_id: "sign-in", name: "Sign In", states: 1, patterns: 1, loaded },
    }),
}));

import { ProjectSelector } from "./ProjectSelector";

let root: Root;
let container: HTMLDivElement;
const onProjectLoad = vi.fn();

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  onProjectLoad.mockClear();
  container = document.createElement("div");
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  vi.unstubAllGlobals();
});

async function clickProject() {
  await act(async () => root.render(createElement(ProjectSelector, { onProjectLoad })));
  const project = [...container.querySelectorAll("button")].find((button) =>
    button.textContent?.includes("Sign In"),
  );
  await act(async () => project!.click());
}

it("selects a project that the runner loaded", async () => {
  loaded = true;
  await clickProject();
  expect(onProjectLoad).toHaveBeenCalledWith("sign-in", "Sign In");
  expect(container.textContent).not.toContain("could not load");
});

it("shows an error when the runner did not load the project", async () => {
  loaded = false;
  await clickProject();
  expect(onProjectLoad).not.toHaveBeenCalled();
  expect(container.textContent).toContain("The runner could not load the project");
});
