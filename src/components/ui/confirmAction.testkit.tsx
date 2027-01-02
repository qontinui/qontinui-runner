/**
 * Mounts a page beside the real question dialog, with only the Tauri `invoke`
 * made up. For the tests of the places that ask before they destroy something.
 */

import { act, type ReactNode } from "react";
import { createRoot } from "react-dom/client";
import { ConfirmActionHost } from "./confirmAction";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

/** An answer, or a function that makes one (and may throw). */
export type Answers = Record<string, unknown>;

/** Body for a mocked `invoke`: answers from `answers`, rejects the rest. */
export async function answerFrom(answers: Answers, command: string, args?: unknown) {
  if (!(command in answers)) throw new Error(`Command ${command} not found`);
  const answer = answers[command];
  return typeof answer === "function" ? (answer as (a: unknown) => unknown)(args) : answer;
}

const settle = () => act(async () => void (await new Promise((r) => setTimeout(r, 20))));
const byId = (id: string) =>
  document.querySelector<HTMLElement>(`[data-ui-bridge-id="confirm-action${id}"]`);

async function click(element: HTMLElement | null | undefined) {
  if (!element) throw new Error("nothing to click");
  await act(async () => element.click());
  await settle();
}

export async function mountWithQuestions(page: ReactNode) {
  const container = document.createElement("div");
  document.body.appendChild(container);
  const root = createRoot(container);
  await act(async () =>
    root.render(
      <>
        {page}
        <ConfirmActionHost />
      </>,
    ),
  );
  await settle();
  return {
    container,
    /** Press the button of the page whose text contains `text`. */
    press: (text: string) =>
      click(
        [...container.querySelectorAll("button")].find(
          // A card header is a button too, and holds the button that is meant.
          (b) => b.textContent?.includes(text) && !b.querySelector("button"),
        ),
      ),
    click,
    /** The open question, or `null`. */
    question: () => {
      const dialog = byId("");
      return (
        dialog && {
          title: dialog.querySelector("h3")?.textContent,
          message: dialog.querySelector("p")?.textContent,
          button: byId(".confirm")?.textContent,
        }
      );
    },
    confirm: () => click(byId(".confirm")),
    cancel: () => click(byId(".cancel")),
    /** The line on the page that says what was done. */
    outcome: () => container.querySelector('[role="status"], [role="alert"]')?.textContent ?? null,
    unmount: async () => {
      // The queue of questions outlives the page: leave none for the next test.
      while (byId("")) await click(byId(".cancel"));
      await act(async () => root.unmount());
      container.remove();
    },
  };
}

export type MountedPage = Awaited<ReturnType<typeof mountWithQuestions>>;
