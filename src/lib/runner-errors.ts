/**
 * Errors of the runner's own window, for the runner's list of its errors.
 *
 * `installWindowErrors()` runs before everything else in `main.tsx`. From then
 * on every `console.error`, every uncaught error, every rejected promise nobody
 * handled and every file of ours that failed to load goes to the Rust command
 * `report_window_error`, which answers with the error's signature.
 *
 * The list takes the text the console shows. Its report to coord never holds
 * it: only the places in our built files ({@link framesOf}) and typed facts.
 */
import { invoke } from "@tauri-apps/api/core";
import type { ShowToastFn } from "@/hooks/useToast";
import { showRunnerError } from "./show-runner-error";

/** The arguments of the Rust command `report_window_error`. */
export interface WindowError {
  text: string;
  /** `assets/index-Dk3x_9aZ.js:10:52311`, the innermost first. */
  frames: string[];
  /** It tells of something the runner ran for the user, not of the runner. */
  relayed: boolean;
}

/** As many places as a report holds. */
const FRAMES_MAX = 10;
const PER_SECOND = 20;
const TEXT_MAX = 4_000;
/** A browser says this when a layout took more than one frame. Nothing failed. */
const HARMLESS = /^ResizeObserver loop /;

type Log = (...args: unknown[]) => void;
type Caller = (...args: never[]) => unknown;

/** `console.error` as it was before {@link installWindowErrors}. */
let native: Log | null = null;
/** How the call that is running is to be counted. */
let mode: "own" | "relayed" | "uncounted" = "own";
/** The function of this module that was called in place of `console.error`. */
let entrance: Caller | null = null;
let answer: Promise<string | null> = Promise.resolve(null);

let second = 0;
let sent = 0;
/** Not sent because of {@link PER_SECOND}; goes along with the next one. */
let lost = 0;
/** The last one that was not sent. It goes when the second is over. */
let held: WindowError | null = null;
let recording = false;

/**
 * The places in our own built files, read from a stack as WebKit
 * (`name@tauri://localhost/assets/a.js:1:2`) or Chromium
 * (`at name (http://tauri.localhost/assets/a.js:1:2)`) writes it.
 */
export function framesOf(stack: string | null | undefined, page = window.location.href): string[] {
  const own = new URL(page);
  return (stack ?? "")
    .split("\n")
    .flatMap((line) => {
      const place = /([a-z][a-z\d+.-]*:\/\/[^\s()]+):(\d+):(\d+)\)?$/.exec(line.trim());
      if (!place || !URL.canParse(place[1])) return [];
      const url = new URL(place[1]);
      if (url.protocol !== own.protocol || url.host !== own.host) return [];
      return [`${url.pathname.slice(1)}:${place[2]}:${place[3]}`];
    })
    .slice(0, FRAMES_MAX);
}

function textOf(value: unknown): string {
  if (typeof value === "string") return value;
  if (value instanceof Error) return `${value.name}: ${value.message}`;
  if (typeof value !== "object" || value === null) return String(value);
  try {
    return JSON.stringify(value) ?? String(value);
  } catch {
    // `String` can throw here too.
    return Object.prototype.toString.call(value);
  }
}

/** The stack of whoever called `callee`, which is `depth` calls above this one. */
function stackAbove(callee: Caller, depth: number): string | undefined {
  if (Error.captureStackTrace) {
    const here: { stack?: string } = {};
    Error.captureStackTrace(here, callee);
    return here.stack;
  }
  // An older WebKit. Its stack begins with this function, without a headline.
  return new Error().stack
    ?.split("\n")
    .slice(depth + 1)
    .join("\n");
}

function send(error: WindowError): Promise<string | null> {
  if (!("__TAURI_INTERNALS__" in window) || HARMLESS.test(error.text)) return Promise.resolve(null);
  const now = Math.floor(Date.now() / 1000);
  if (now !== second) {
    second = now;
    sent = 0;
  }
  if (sent >= PER_SECOND) {
    if (held) lost += 1;
    else setTimeout(sendHeld, 1000);
    held = error;
    return Promise.resolve(null);
  }
  sent += 1;
  const lostBefore = lost;
  lost = 0;
  // A failure here must not be logged: the log is what brought us here.
  try {
    return invoke<string>("report_window_error", { error, lost: lostBefore }).catch(() => {
      lost += lostBefore + 1;
      return null;
    });
  } catch {
    lost += lostBefore + 1;
    return Promise.resolve(null);
  }
}

function sendHeld() {
  const error = held;
  held = null;
  if (error) void send(error);
}

/** It never throws: its callers are in the middle of handling an error. */
function record(
  args: unknown[],
  stack: string | undefined,
  relayed = false,
): Promise<string | null> {
  // Reading a value can run its code, and that can log.
  if (recording) return Promise.resolve(null);
  recording = true;
  try {
    const thrown = args.find((arg) => arg instanceof Error);
    const inside = framesOf(thrown?.stack);
    return send({
      text: args.map(textOf).join(" ").slice(0, TEXT_MAX),
      frames: inside.length > 0 ? inside : framesOf(stack),
      relayed,
    });
  } catch {
    lost += 1;
    return Promise.resolve(null);
  } finally {
    recording = false;
  }
}

function logAs(as: typeof mode, from: Caller, args: unknown[]) {
  const before = { mode, entrance };
  mode = as;
  entrance = from;
  try {
    console.error(...args);
  } finally {
    ({ mode, entrance } = before);
  }
}

/**
 * `console.error` for a failure of something the runner ran for the user: a
 * process, a workflow, a playbook. It is listed under its own heading and never
 * reported.
 */
export function relayedError(...args: unknown[]): void {
  logAs("relayed", relayedError, args);
}

/** For a function that logs on behalf of its own caller. */
export function logErrorFor(from: Caller, args: unknown[]): void {
  logAs("own", from, args);
}

/** How long a message waits for the signature of its error. */
const ANSWER_WITHIN = 1000;

/**
 * Log a failure and show `message` for it. When the failure is on the list of
 * the runner's errors, the message leads there.
 */
export async function showFailure(
  show: ShowToastFn,
  message: string,
  ...logged: unknown[]
): Promise<void> {
  answer = Promise.resolve(null);
  logAs("own", showFailure, logged);
  const late = new Promise<null>((done) => setTimeout(() => done(null), ANSWER_WITHIN));
  const sig = await Promise.race([answer, late]);
  const action = { label: "Show in Runner Errors", onClick: () => showRunnerError(sig ?? "") };
  show(message, "error", sig ? action : undefined);
}

/** A part of the page crashed and an error boundary took its place: one line, one entry. */
export function reportCrashOfPage(error: unknown, componentStack: string | null | undefined): void {
  logAs("uncounted", reportCrashOfPage, [
    "A part of the page crashed:",
    error,
    componentStack ?? "",
  ]);
  void record([error], undefined);
}

function onError(event: Event) {
  if (event instanceof ErrorEvent) {
    const place = `at ${event.filename}:${event.lineno}:${event.colno}`;
    void record([event.error ?? event.message], place);
    return;
  }
  // Only the capture phase hears of a script, style or image that did not load.
  const url = event.target instanceof Element && ownFileOf(event.target);
  if (url) void record([`Failed to load ${url}`], undefined);
}

function ownFileOf(element: Element): string | null {
  const from = element.getAttribute("src") ?? element.getAttribute("href");
  if (!from || !URL.canParse(from, window.location.href)) return null;
  const url = new URL(from, window.location.href);
  const own = url.protocol === window.location.protocol && url.host === window.location.host;
  return own ? url.pathname : null;
}

/** What the script in `index.html` met before this module was there. */
interface BootError {
  msg?: string;
  reason?: string;
  src?: string;
  line?: number;
  col?: number;
  stack?: string | null;
}

export function installWindowErrors(): void {
  if (native) return;
  const original: Log = console.error.bind(console);
  native = original;

  // `inner` is what somebody else puts in place of `console.error` later, such
  // as the UI Bridge's capture. We stay outside it, so that the first place in
  // the stack is the caller's and not that wrapper's. It calls us as what it
  // found before; then we are inside and the original's turn has come.
  let inner: Log = original;
  let inside = false;
  const outer: Log = (...args) => {
    if (inside) {
      original(...args);
      return;
    }
    inside = true;
    try {
      inner(...args);
    } finally {
      inside = false;
    }
    if (mode !== "uncounted") {
      // Above `outer` are `logAs` and the entrance, when there is one.
      const stack = entrance ? stackAbove(entrance, 3) : stackAbove(outer, 1);
      answer = record(args, stack, mode === "relayed");
    }
  };
  Object.defineProperty(console, "error", {
    configurable: true,
    enumerable: true,
    get: () => outer,
    set: (log: Log) => {
      inner = log;
    },
  });

  window.addEventListener("error", onError, true);
  window.addEventListener("unhandledrejection", (event) => {
    void record([event.reason], undefined);
  });

  const { __BOOT_ERRORS: early = [] } = window as { __BOOT_ERRORS?: BootError[] };
  for (const { msg, reason, src, line, col, stack } of early) {
    void record([msg ?? reason ?? "unknown"], stack ?? `at ${src}:${line}:${col}`);
  }
}
