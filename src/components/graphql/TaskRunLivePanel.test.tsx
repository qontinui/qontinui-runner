// @vitest-environment jsdom
/**
 * Deleting a run from its live panel, over the real hooks and the real Apollo
 * cache: the deleted run leaves the cache, which empties the panel.
 */

import { act, type ReactElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ApolloClient, ApolloLink, InMemoryCache, Observable } from "@apollo/client";
import { ApolloProvider } from "@apollo/client/react";

// Polls the runner by itself and has no part in this.
vi.mock("../error-monitor/RunErrorSummary", () => ({ RunErrorSummary: () => null }));

import { ConfirmActionHost } from "@/components/ui/confirmAction";
import { TaskRunLivePanel } from "./TaskRunLivePanel";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const byId = (id: string) =>
  document.querySelector<HTMLButtonElement>(`[data-ui-bridge-id="${id}"]`);
const settle = () => act(async () => void (await new Promise((r) => setTimeout(r, 20))));
const DONE = 'The run "nightly" is deleted.';

let root: Root;
let container: HTMLDivElement;
let client: ApolloClient;
/** What the runner answers to the delete. */
let answer: boolean | Error;
let deletes: number;

/** A run as the query asks for it. */
const run = (id: string, taskName: string) => ({
  __typename: "GqlTaskRun",
  id,
  taskName,
  prompt: null,
  taskType: "task",
  status: "complete",
  sessionsCount: 1,
  maxSessions: null,
  autoContinue: false,
  errorMessage: null,
  configId: null,
  workflowName: null,
  workflowId: null,
  summary: null,
  goalAchieved: null,
  remainingWork: null,
  workflowType: null,
  parentTaskRunId: null,
  rootTaskRunId: null,
  depth: 0,
  isReflection: false,
  isFollowUp: false,
  isFixer: false,
  isMetaOptimizer: false,
  createdAt: "2026-01-01T00:00:00Z",
  updatedAt: "2026-01-01T00:00:00Z",
  completedAt: null,
});

/** The runs the runner has; a deleted one is gone from its next answer too. */
let runs: Map<string, ReturnType<typeof run>>;

const runner = new ApolloLink(
  (operation) =>
    new Observable((observer) => {
      const reply = (data: Record<string, unknown>) => {
        observer.next({ data });
        observer.complete();
      };
      switch (operation.operationName) {
        case "TaskRun":
          return reply({
            taskRun: runs.get(operation.variables.id as string) ?? null,
          });
        case "TaskRuns":
          return reply({ taskRuns: [] });
        case "FindingSummary":
          return reply({ findingSummary: null });
        case "TaskRunOutput":
          return reply({ taskRunOutput: null });
        case "DeleteTaskRun":
          deletes += 1;
          if (answer instanceof Error) return observer.error(answer);
          if (answer) runs.delete(operation.variables.id as string);
          return reply({ deleteTaskRun: answer });
      }
    }),
);

const show = async (panel: ReactElement) => {
  await act(async () =>
    root.render(
      <ApolloProvider client={client}>
        {panel}
        <ConfirmActionHost />
      </ApolloProvider>,
    ),
  );
  await settle();
};
const ask = async () => {
  await act(async () => container.querySelector<HTMLElement>('[title="Delete"]')?.click());
};
const answerWith = async (button: "confirm" | "cancel") => {
  await act(async () => byId(`confirm-action.${button}`)?.click());
  await settle();
};

beforeEach(async () => {
  answer = true;
  deletes = 0;
  runs = new Map([
    ["r1", run("r1", "nightly")],
    ["r2", run("r2", "weekly")],
  ]);
  client = new ApolloClient({
    link: runner,
    cache: new InMemoryCache({ typePolicies: { GqlTaskRun: { keyFields: ["id"] } } }),
  });
  container = document.body.appendChild(document.createElement("div"));
  root = createRoot(container);
  await show(<TaskRunLivePanel taskRunId="r1" />);
  expect(container.textContent).toContain("nightly");
});
afterEach(async () => {
  await act(async () => byId("confirm-action.cancel")?.click());
  await act(async () => root.unmount());
  container.remove();
});

describe("deleting a run from its live panel", () => {
  it("says what is lost and what stays, and deletes nothing after Cancel", async () => {
    await ask();
    expect(byId("confirm-action")?.querySelector("h3")?.textContent).toBe(
      'Delete the run "nightly"?',
    );
    expect(byId("confirm-action")?.textContent).toContain(
      "Its output, events, findings and results are deleted too. Files on your disk stay, saved screenshots included. This cannot be undone.",
    );
    await answerWith("cancel");
    expect(deletes).toBe(0);
  });

  it("says that the run is deleted although it has left the cache", async () => {
    await ask();
    await answerWith("confirm");
    expect(deletes).toBe(1);
    expect(client.cache.extract()).not.toHaveProperty(["GqlTaskRun:r1"]);
    expect(container.querySelector("[role=status]")?.textContent).toBe(DONE);
  });

  it("shows the next run, not the deleted one's result, when another is selected", async () => {
    await ask();
    await answerWith("confirm");
    await show(<TaskRunLivePanel taskRunId="r2" />);
    expect(container.textContent).toContain("weekly");
    expect(container.textContent).not.toContain(DONE);
  });

  it.each([
    [new Error("disk full"), "disk full"],
    [false, "the runner did not find it"],
  ])("keeps the run on the page when it was not deleted", async (refusal, reason) => {
    answer = refusal;
    const evict = vi.spyOn(client.cache, "evict");
    await ask();
    await answerWith("confirm");
    expect(container.querySelector("[role=alert]")?.textContent).toBe(
      `The run "nightly" was not deleted: ${reason}`,
    );
    expect(container.querySelector("h3")?.textContent).toBe("nightly");
    expect(evict).not.toHaveBeenCalled();
  });
});
