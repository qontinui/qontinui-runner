/**
 * Does this window still paint, and are its commands still answered?
 *
 * A pong proves neither: it needs no frame and no answer of a Tauri command. So
 * the page keeps two questions open and reports with every pong how long each
 * has been waiting. It keeps no history.
 */

import { invoke } from "@tauri-apps/api/core";

export interface WindowClockReading {
  /** How long the page has been waiting for a frame; 0 = it is not waiting. */
  frameWaitMs: number;
  /** How long it has been waiting for the answer of a command. */
  answerWaitMs: number;
  /** The page is not on screen, so it gets no frames and waits for none. */
  hidden: boolean;
}

/**
 * A command that has not been answered for this long is sent once more, so that
 * a single lost answer does not read as a page without answers for ever.
 */
const ASK_AGAIN_MS = 60_000;

interface Wait {
  since: number;
  askedAgain: boolean;
}

/** The open questions. An answer counts only for the object it was asked with. */
let frame: Wait | null = null;
let answer: Wait | null = null;

function isHidden(): boolean {
  return typeof document !== "undefined" && document.visibilityState === "hidden";
}

function askForFrame(): void {
  if (isHidden()) {
    // The callbacks are kept and run when the page is shown again. By then the
    // wait says nothing about painting, so it is forgotten.
    frame = null;
    return;
  }
  if (frame) return;
  const asked: Wait = { since: performance.now(), askedAgain: false };
  frame = asked;
  // The first callback runs before its frame is painted, the second after.
  requestAnimationFrame(() =>
    requestAnimationFrame(() => {
      if (frame === asked) frame = null;
    }),
  );
}

function askForAnswer(): void {
  const now = performance.now();
  if (answer && (answer.askedAgain || now - answer.since <= ASK_AGAIN_MS)) return;
  const asked: Wait = answer ?? { since: now, askedAgain: false };
  asked.askedAgain = answer !== null;
  answer = asked;
  const answered = () => {
    if (answer === asked) answer = null;
  };
  // An error is an answer too.
  invoke("window_answer_probe").then(answered, answered);
}

/** Ask for a frame and for an answer, where no such question is open. */
export function askWindow(): void {
  askForFrame();
  askForAnswer();
}

/** How long the open questions have been waiting. */
export function readWindowClock(): WindowClockReading {
  const now = performance.now();
  const waited = (wait: Wait | null) => (wait ? Math.max(0, Math.round(now - wait.since)) : 0);
  const hidden = isHidden();
  return {
    frameWaitMs: hidden ? 0 : waited(frame),
    answerWaitMs: waited(answer),
    hidden,
  };
}
