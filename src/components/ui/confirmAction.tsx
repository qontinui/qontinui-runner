/**
 * `confirmAction()` asks the user a yes/no question and resolves with the answer.
 *
 * It replaces `window.confirm` everywhere in this app. `tauri-plugin-dialog`
 * swaps `window.confirm` for an ASYNC function, so `if (!confirm(...)) return;`
 * reads a promise, a promise is truthy, and the action runs before the user has
 * answered. "Clear All Storage" deleted the files while its question was still
 * on the screen. An eslint rule (`eslint.config.js`) refuses `confirm` for that
 * reason: a call the compiler accepts must not be the one that loses data.
 *
 * The question is drawn by the app, not by the operating system, so it looks
 * like the rest of the app and the UI Bridge can read and answer it.
 */

import { useEffect, useSyncExternalStore } from "react";
import { createPortal } from "react-dom";
import { confirm as systemConfirm } from "@tauri-apps/plugin-dialog";
import { ConfirmDialog } from "./ConfirmDialog";

/** No field has a default: "Are you sure?" and "Continue" tell nobody what is lost. */
export interface ConfirmActionQuestion {
  /** Names the act and the thing: `Delete the trigger "nightly build"?` */
  title: string;
  /** What is lost, what stays, and the way back (or "This cannot be undone."). */
  message: string;
  /** Repeats the act: "Delete", "Roll back". Never "OK". */
  confirmText: string;
  /** `danger` (red, the default) is for an act without a way back. */
  variant?: "warning" | "info" | "danger";
}

interface PendingQuestion extends ConfirmActionQuestion {
  answer: (yes: boolean) => void;
}

const CANCEL_ID = "confirm-action.cancel";

let queue: readonly PendingQuestion[] = [];
const listeners = new Set<() => void>();

function publish(next: readonly PendingQuestion[]): void {
  queue = next;
  for (const listener of listeners) listener();
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

/**
 * Resolves `true` only when the user pressed the confirm button. A window
 * without a mounted {@link ConfirmActionHost} asks with the system dialog.
 */
export function confirmAction(ask: ConfirmActionQuestion): Promise<boolean> {
  if (listeners.size === 0) {
    return systemConfirm(ask.message, {
      title: ask.title,
      kind: "warning",
      okLabel: ask.confirmText,
      cancelLabel: "Cancel",
    });
  }
  return new Promise((resolve) => {
    const question: PendingQuestion = {
      ...ask,
      answer: (yes) => {
        publish(queue.filter((q) => q !== question));
        resolve(yes);
      },
    };
    publish([...queue, question]);
  });
}

/** Draws the oldest open question. Mounted once per window, in `App`. */
export function ConfirmActionHost() {
  const question = useSyncExternalStore(subscribe, () => queue[0]);

  // The keyboard starts on Cancel: Enter pressed by habit must not delete.
  useEffect(() => {
    if (!question) return;
    const before = document.activeElement;
    document.querySelector<HTMLButtonElement>(`[data-ui-bridge-id="${CANCEL_ID}"]`)?.focus();
    // Capture, so that Escape answers the question and does not also close the
    // panel behind it.
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      e.stopImmediatePropagation();
      question.answer(false);
    };
    window.addEventListener("keydown", onKey, true);
    return () => {
      window.removeEventListener("keydown", onKey, true);
      if (before instanceof HTMLElement && before.isConnected) before.focus();
    };
  }, [question]);

  if (!question) return null;
  // Above every other layer of the app: a question behind a panel reads as a hang.
  return createPortal(
    <div className="relative z-[30000]">
      <ConfirmDialog
        open
        title={question.title}
        message={question.message}
        variant={question.variant ?? "danger"}
        confirmText={question.confirmText}
        dialogId="confirm-action"
        confirmId="confirm-action.confirm"
        cancelId={CANCEL_ID}
        onClose={() => question.answer(false)}
        onConfirm={() => question.answer(true)}
      />
    </div>,
    document.body,
  );
}
