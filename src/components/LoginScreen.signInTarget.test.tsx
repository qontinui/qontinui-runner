// @vitest-environment jsdom
/**
 * The first-run LoginScreen's sign-in target, entered through the REAL screen:
 * the component is rendered (React 19 `createRoot` + `act`, the
 * `StatusIndicator.errorBanner.test.tsx` pattern), `invoke` is mocked, the
 * "Sign in with Qontinui" button is clicked, and the `cognito_sign_in` payload's
 * `backendUrl` is asserted. LoginScreen is a "gate" surface: a machine-local
 * saved URL is never its target, a remote one the build dials is. An
 * UNBOUNDED target (rejected read, settingsFault, missing verdict — after one
 * automatic re-read on the re-readable arms) starts no sign-in: the
 * SignInFallbackNotice asks first.
 *
 * The screen also reads the status itself (`useSavedBackendStatus`) for its
 * display-only "Signs in to" line: ONCE at mount, again on each
 * `web-integration-changed`, and once each time a sign-in settles. Every
 * status read is routed by the phase that issued it (`routedRead`): `mount`,
 * `event`, `settle` or `click`. Only click reads draw on the `statusReplies`
 * queue, and the click-time read counts (`clickReads()`) exclude the rest.
 */

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invokeMock = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args),
}));
/** The handlers `listen` registered, by event, so a test can fire one. */
const listeners = vi.hoisted(() => new Map<string, (event: unknown) => void>());
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn((event: string, handler: (event: unknown) => void) => {
    listeners.set(event, handler);
    return Promise.resolve(() => {});
  }),
}));

import { LoginScreen } from "./LoginScreen";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

let host: HTMLDivElement;
let root: Root;
let status: unknown;
/** Per-read replies for `get_web_integration_status` issued after mount,
 *  consumed in order before `status` applies; an Error rejects the read. */
let statusReplies: unknown[];
/** The reply to reads issued during mount (the "Signs in to" line's read);
 *  `undefined` answers `status`. An Error rejects, a Promise is returned as-is. */
let mountStatus: unknown;
/** True once the screen has mounted: reads from then on are click-time reads
 *  unless a `web-integration-changed` event issued them. */
let mounted: boolean;
/** The reply to the hook's re-read that `fireWebIntegrationChanged` issues. */
let eventReply: unknown;
let inEvent: boolean;
/** Which phase issued each `get_web_integration_status` read. */
let readLog: ("mount" | "event" | "click" | "settle" | "release")[];
/** True while `typeInto` edits a field: a read issued then is the re-read a
 *  dropped hold triggers (`release`). */
let inEdit: boolean;
/** The reply to that re-read; `undefined` answers the mount status. */
let releaseReply: unknown;
/** Sign-ins that have settled and whose post-settle re-read has not been
 *  issued yet; the next non-mount, non-event read is that re-read. */
let settlesPending: number;
/** The last sign-in's target and outcome, for the default settle reply. */
let lastSignIn: { backendUrl: string; ok: boolean } | null;
/** The reply to the post-settle re-read; `undefined` answers what the runner
 *  would now hold: the URL a successful sign-in wrote back (`finalize_signed_in`),
 *  or the mount status after a failed one. */
let settleReply: unknown;
/** The reply to `cognito_sign_in` / `cognito_sign_in_password`; `undefined`
 *  answers success. An Error rejects, a Promise is returned as-is. */
let signInReply: unknown;

function replyOf(reply: unknown): Promise<unknown> {
  if (reply instanceof Promise) return reply;
  return reply instanceof Error ? Promise.reject(reply) : Promise.resolve(reply);
}

/** Answer a status read by the phase that issued it, so only click-time reads
 *  draw on `clickReply`:
 *    - `mount` — before `render()` / `clickSignIn()` marked the mount done:
 *      `mountStatus` (`status` when unset).
 *    - `event` — issued by `fireWebIntegrationChanged`: `eventReply`.
 *    - `settle` — the re-read after a settled sign-in: `settleReply`, or what
 *      the runner would now hold (`defaultSettleReply`).
 *    - `release` — the re-read after an edit dropped a held sign-in without a
 *      run (issued inside `typeInto`): `releaseReply`, or the mount status.
 *    - `click` — everything else: `clickReply()`.
 *  The screen's single hook never remounts, so there is no remount phase. */
function routedRead(clickReply: () => unknown): Promise<unknown> {
  if (!mounted) {
    readLog.push("mount");
    return replyOf(mountStatus === undefined ? status : mountStatus);
  }
  if (inEvent) {
    readLog.push("event");
    return replyOf(eventReply);
  }
  if (inEdit) {
    readLog.push("release");
    if (releaseReply !== undefined) return replyOf(releaseReply);
    return replyOf(mountStatus === undefined ? status : mountStatus);
  }
  if (settlesPending > 0) {
    settlesPending -= 1;
    readLog.push("settle");
    return replyOf(settleReply !== undefined ? settleReply : defaultSettleReply());
  }
  readLog.push("click");
  return replyOf(clickReply());
}

/** A saved remote the build dials — what `finalize_signed_in` leaves behind. */
function savedRemote(backendUrl: string) {
  return {
    backendUrl,
    settingsFault: null,
    backendUrlMachineLocal: false,
    backendUrlRefused: false,
  };
}

function defaultSettleReply(): unknown {
  if (lastSignIn?.ok) return savedRemote(lastSignIn.backendUrl);
  return mountStatus === undefined ? status : mountStatus;
}

const SIGNED_IN = { userId: "u", email: null, tenantId: null, deviceId: "d" };

/** Answer `cognito_sign_in` / `cognito_sign_in_password` with `signInReply`
 *  (default: success), recording the settle so the next read routes to "settle". */
function answerSignIn(args: unknown): Promise<unknown> {
  const backendUrl = (args as { backendUrl: string }).backendUrl;
  const reply = signInReply !== undefined ? replyOf(signInReply) : Promise.resolve(SIGNED_IN);
  return reply.then(
    (value) => {
      lastSignIn = { backendUrl, ok: true };
      settlesPending += 1;
      return value;
    },
    (err: unknown) => {
      lastSignIn = { backendUrl, ok: false };
      settlesPending += 1;
      throw err;
    },
  );
}

/** A pending sign-in whose browser failed to launch: PendingSignInNotice shows
 *  it at once WHILE active, so a stuck `pending` would be visible. */
const PENDING_NO_BROWSER = {
  attemptId: 1,
  authorizeUrl: "https://auth.example.test/authorize",
  browserLaunchError: "no browser",
  callbackPort: 53682,
  startedAtUnix: 0,
};

beforeEach(() => {
  statusReplies = [];
  status = undefined;
  mountStatus = undefined;
  mounted = false;
  eventReply = undefined;
  inEvent = false;
  readLog = [];
  signInReply = undefined;
  settlesPending = 0;
  lastSignIn = null;
  settleReply = undefined;
  inEdit = false;
  releaseReply = undefined;
  listeners.clear();
  invokeMock.mockReset();
  invokeMock.mockImplementation((cmd: string, args?: unknown) => {
    if (cmd === "get_web_integration_status") {
      return routedRead(() => (statusReplies.length > 0 ? statusReplies.shift() : status));
    }
    if (cmd === "cognito_sign_in" || cmd === "cognito_sign_in_password") {
      return answerSignIn(args);
    }
    if (cmd === "cognito_pending_sign_in") return Promise.resolve(PENDING_NO_BROWSER);
    return Promise.resolve(undefined);
  });
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
});

afterEach(() => {
  act(() => root.unmount());
  host.remove();
});

/** Mark the mount done: later status reads are click-time (or event) reads.
 *  The mount issues exactly one read — the hook's. */
function markMounted() {
  mounted = true;
  expect(readLog).toEqual(["mount"]);
}

async function clickSignIn(): Promise<string | undefined> {
  await act(async () => {
    root.render(<LoginScreen />);
  });
  markMounted();
  const button = host.querySelector<HTMLButtonElement>('[data-testid="cognito-sign-in"]');
  expect(button).not.toBeNull();
  await act(async () => {
    button!.click();
  });
  await act(async () => {});
  const call = invokeMock.mock.calls.find(([cmd]) => cmd === "cognito_sign_in");
  expect(call).toBeDefined();
  return (call![1] as { backendUrl?: string }).backendUrl;
}

describe("LoginScreen sign-in target (gate surface)", () => {
  it("signs in against production when the saved URL is machine-local, even though this build would dial it", async () => {
    status = {
      backendUrl: "http://127.0.0.1:8000",
      settingsFault: null,
      backendUrlMachineLocal: true,
      backendUrlRefused: false,
    };
    expect(await clickSignIn()).toBe("https://api.qontinui.io");
  });

  it("signs in against production for a saved IPv6-unspecified bind-all backend the runner classes machine-local", async () => {
    // The runner's verdict, not a TS host check, decides: the IPv6 unspecified
    // host is machine-local, so a first-run screen does not dial it.
    status = {
      backendUrl: "http://[::]:8000",
      settingsFault: null,
      backendUrlMachineLocal: true,
      backendUrlRefused: false,
    };
    expect(await clickSignIn()).toBe("https://api.qontinui.io");
  });

  it("signs in against a saved remote backend the build dials", async () => {
    status = {
      backendUrl: "https://backend.example.com",
      settingsFault: null,
      backendUrlMachineLocal: false,
      backendUrlRefused: false,
    };
    expect(await clickSignIn()).toBe("https://backend.example.com");
  });
});

// ---------------------------------------------------------------------------
// Unbounded target: the screen withholds and asks.
// ---------------------------------------------------------------------------

const REMOTE = {
  backendUrl: "https://backend.example.com",
  settingsFault: null,
  backendUrlMachineLocal: false,
  backendUrlRefused: false,
};
const FAULTED = { ...REMOTE, settingsFault: { path: "settings.json", error: "bad" } };
const NO_VERDICT = { backendUrl: "https://backend.example.com", settingsFault: null };

function calls(cmd: string) {
  return invokeMock.mock.calls.filter(([c]) => c === cmd);
}

/** `get_web_integration_status` reads the click path issued. */
function clickReads() {
  return readLog.filter((phase) => phase === "click");
}

/** The post-settle re-reads (one per settled sign-in). */
function releaseReads() {
  return readLog.filter((phase) => phase === "release");
}

function settleReads() {
  return readLog.filter((phase) => phase === "settle");
}

/** Fire `web-integration-changed`; the hook's re-read is answered by `reply`. */
async function fireWebIntegrationChanged(reply: unknown) {
  const handler = listeners.get("web-integration-changed");
  expect(handler).toBeDefined();
  eventReply = reply;
  inEvent = true;
  try {
    handler!({});
  } finally {
    inEvent = false;
  }
  await settle();
}

const q = <T extends Element = HTMLElement>(sel: string) => host.querySelector<T>(sel);

async function settle() {
  for (let i = 0; i < 4; i++) await act(async () => {});
}

async function render() {
  await act(async () => {
    root.render(<LoginScreen />);
  });
  markMounted();
  await settle();
}

async function click(sel: string) {
  const el = q<HTMLButtonElement>(sel);
  expect(el).not.toBeNull();
  expect(el!.disabled).toBe(false);
  await act(async () => {
    el!.click();
  });
  await settle();
}

function typeInto(sel: string, value: string) {
  const el = q<HTMLInputElement>(sel)!;
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
  inEdit = true;
  try {
    act(() => {
      setter.call(el, value);
      el.dispatchEvent(new Event("input", { bubbles: true }));
    });
  } finally {
    inEdit = false;
  }
}

async function submitPassword(email = "op@example.test", password = "hunter2") {
  typeInto("#email", email);
  typeInto("#password", password);
  await click("#button-sign-in-password");
}

describe("LoginScreen unbounded sign-in target (gate surface)", () => {
  it("withholds the sign-in after a rejected read and its re-read: notice shown, no cognito_sign_in, nothing claims a sign-in in flight", async () => {
    statusReplies = [new Error("ipc down"), new Error("ipc down")];
    await render();
    await click('[data-testid="cognito-sign-in"]');
    expect(clickReads()).toHaveLength(2);
    expect(calls("cognito_sign_in")).toHaveLength(0);
    expect(q("#signin-fallback-notice")).not.toBeNull();
    expect(q("#signin-fallback-notice")!.textContent).toContain(
      "Couldn't read this runner's saved backend settings (",
    );
    expect(q("#signin-fallback-production")!.textContent).toBe("Sign in to api.qontinui.io");
    expect(q("#signin-fallback-effect")!.textContent).toBe(
      "This signs in to production and, if the runner's settings are readable, sets its backend to production.",
    );
    expect(q("#signin-fallback-retry")!.textContent).toBe("Retry and sign in");
    // `loading` / `pending` were cleared: no spinner, no pending-sign-in notice.
    expect(host.textContent).not.toContain("Opening browser…");
    expect(host.textContent).not.toContain("No browser to use?");
    expect(q<HTMLButtonElement>('[data-testid="cognito-sign-in"]')!.disabled).toBe(false);
  });

  it("withholds the PASSWORD sign-in after a rejected read and its re-read: cognito_sign_in_password not invoked", async () => {
    statusReplies = [new Error("ipc down"), new Error("ipc down")];
    await render();
    await submitPassword();
    expect(calls("cognito_sign_in_password")).toHaveLength(0);
    expect(q("#signin-fallback-notice")).not.toBeNull();
    expect(host.textContent).not.toContain("Signing in…");
  });

  it("'Sign in to api.qontinui.io' runs the held hosted sign-in against production", async () => {
    statusReplies = [new Error("ipc down"), new Error("ipc down")];
    await render();
    await click('[data-testid="cognito-sign-in-github"]');
    await click("#signin-fallback-production");
    expect(calls("cognito_sign_in")).toHaveLength(1);
    expect(calls("cognito_sign_in")[0][1]).toEqual({
      backendUrl: "https://api.qontinui.io",
      identityProvider: "GitHub",
    });
    // The explicit choice issues no further status read.
    expect(clickReads()).toHaveLength(2);
    expect(q("#signin-fallback-notice")).toBeNull();
  });

  it("editing the email or password while a password sign-in is held drops the held sign-in, so stale credentials are never sent", async () => {
    statusReplies = [new Error("ipc down"), new Error("ipc down")];
    await render();
    await submitPassword("op@example.test", "hunter2");
    expect(q("#signin-fallback-notice")).not.toBeNull();
    typeInto("#password", "hunter3");
    await settle();
    expect(q("#signin-fallback-notice")).toBeNull();
    expect(calls("cognito_sign_in_password")).toHaveLength(0);
  });

  it("the password path's held action keeps its email and password", async () => {
    statusReplies = [new Error("ipc down"), new Error("ipc down")];
    await render();
    await submitPassword("op@example.test", "hunter2");
    await click("#signin-fallback-production");
    expect(calls("cognito_sign_in_password")).toHaveLength(1);
    expect(calls("cognito_sign_in_password")[0][1]).toEqual({
      email: "op@example.test",
      password: "hunter2",
      backendUrl: "https://api.qontinui.io",
    });
  });

  it("a rejected read whose automatic re-read succeeds shows no notice and signs in to the saved remote", async () => {
    statusReplies = [new Error("ipc down"), REMOTE];
    await render();
    await click('[data-testid="cognito-sign-in"]');
    expect(q("#signin-fallback-notice")).toBeNull();
    expect(calls("cognito_sign_in")).toHaveLength(1);
    expect((calls("cognito_sign_in")[0][1] as { backendUrl: string }).backendUrl).toBe(
      "https://backend.example.com",
    );
  });

  it("a persistent settingsFault shows the notice with the fault's effect line", async () => {
    statusReplies = [FAULTED, FAULTED];
    await render();
    await click('[data-testid="cognito-sign-in"]');
    expect(calls("cognito_sign_in")).toHaveLength(0);
    expect(q("#signin-fallback-effect")!.textContent).toBe(
      "This signs in to production. The runner's saved backend can't be changed while its settings are unreadable.",
    );
    expect(q("#signin-fallback-retry")).not.toBeNull();
  });

  it("a missing verdict shows the notice with no Retry, after exactly one status read", async () => {
    statusReplies = [NO_VERDICT, REMOTE];
    await render();
    await click('[data-testid="cognito-sign-in"]');
    expect(clickReads()).toHaveLength(1);
    expect(calls("cognito_sign_in")).toHaveLength(0);
    expect(q("#signin-fallback-notice")).not.toBeNull();
    expect(q("#signin-fallback-retry")).toBeNull();
    expect(q("#signin-fallback-effect")!.textContent).toBe(
      "This sets the runner's backend to production.",
    );
  });

  it("'Retry and sign in' issues ONE read and, now bounded, signs in to the saved target", async () => {
    statusReplies = [new Error("ipc down"), new Error("ipc down"), REMOTE];
    await render();
    await click('[data-testid="cognito-sign-in-google"]');
    expect(clickReads()).toHaveLength(2);
    await click("#signin-fallback-retry");
    expect(clickReads()).toHaveLength(3);
    expect(calls("cognito_sign_in")).toHaveLength(1);
    expect(calls("cognito_sign_in")[0][1]).toEqual({
      backendUrl: "https://backend.example.com",
      identityProvider: "Google",
    });
    expect(q("#signin-fallback-notice")).toBeNull();
  });

  it("'Retry and sign in' that is still unbounded keeps the notice, with the new reason, and signs in nowhere", async () => {
    statusReplies = [new Error("ipc down"), new Error("ipc down"), FAULTED];
    await render();
    await click('[data-testid="cognito-sign-in"]');
    await click("#signin-fallback-retry");
    expect(clickReads()).toHaveLength(3);
    expect(calls("cognito_sign_in")).toHaveLength(0);
    expect(q("#signin-fallback-effect")!.textContent).toContain("can't be changed");
  });

  it("'Retry and sign in' reads 'Reading…' and is disabled while its read is in flight", async () => {
    let resolveRead!: (v: unknown) => void;
    statusReplies = [
      new Error("ipc down"),
      new Error("ipc down"),
      new Promise((r) => {
        resolveRead = r;
      }),
    ];
    // A pending Promise is passed through as the reply.
    invokeMock.mockImplementation((cmd: string, args?: unknown) => {
      if (cmd === "get_web_integration_status") {
        return routedRead(() => statusReplies.shift() ?? REMOTE);
      }
      if (cmd === "cognito_sign_in") return answerSignIn(args);
      return Promise.resolve(null);
    });
    await render();
    await click('[data-testid="cognito-sign-in"]');
    await click("#signin-fallback-retry");
    const retry = q<HTMLButtonElement>("#signin-fallback-retry")!;
    expect(retry.textContent).toBe("Reading…");
    expect(retry.disabled).toBe(true);
    expect(q<HTMLButtonElement>("#signin-fallback-production")!.disabled).toBe(true);
    await act(async () => resolveRead(REMOTE));
    await settle();
    expect(calls("cognito_sign_in")).toHaveLength(1);
  });
  it("editing the password while 'Retry and sign in' is reading drops the retry's result: the stale credentials are never sent", async () => {
    let resolveRead!: (v: unknown) => void;
    statusReplies = [
      new Error("ipc down"),
      new Error("ipc down"),
      new Promise((r) => {
        resolveRead = r;
      }),
    ];
    invokeMock.mockImplementation((cmd: string, args?: unknown) => {
      if (cmd === "get_web_integration_status") {
        return routedRead(() => statusReplies.shift() ?? REMOTE);
      }
      if (cmd === "cognito_sign_in_password") return answerSignIn(args);
      return Promise.resolve(null);
    });
    await render();
    await submitPassword("op@example.test", "hunter2");
    await click("#signin-fallback-retry");
    expect(q("#signin-fallback-retry")!.textContent).toBe("Reading…");
    typeInto("#password", "hunter3");
    await act(async () => resolveRead(REMOTE));
    await settle();
    expect(calls("cognito_sign_in_password")).toHaveLength(0);
    expect(q("#signin-fallback-notice")).toBeNull();
  });
});

// ---------------------------------------------------------------------------
// The display-only "Signs in to" line: shown only for a BOUNDED target.
// ---------------------------------------------------------------------------

const MACHINE_LOCAL = {
  backendUrl: "http://127.0.0.1:8000",
  settingsFault: null,
  backendUrlMachineLocal: true,
  backendUrlRefused: false,
};
const OTHER_REMOTE = { ...REMOTE, backendUrl: "https://other.example.com" };
const NOTHING_SAVED = {
  backendUrl: "",
  settingsFault: null,
  backendUrlMachineLocal: false,
  backendUrlRefused: false,
};

describe("LoginScreen 'Signs in to' line (gate surface)", () => {
  it("names the saved remote host, with no reason line", async () => {
    mountStatus = REMOTE;
    await render();
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to backend.example.com");
    expect(q("#signin-target-reason")).toBeNull();
  });

  it("names production, with the reason, when nothing is saved", async () => {
    mountStatus = NOTHING_SAVED;
    await render();
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to api.qontinui.io");
    expect(q("#signin-target-reason")!.textContent).toBe("No backend URL is saved.");
  });

  it("names production, with the reason, when the saved URL is machine-local on this gate screen", async () => {
    mountStatus = MACHINE_LOCAL;
    await render();
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to api.qontinui.io");
    expect(q("#signin-target-reason")!.textContent).toBe(
      "The saved backend URL is machine-local, and this first-run sign-in screen does not use machine-local backends.",
    );
  });

  it("shows no line when the runner's verdict is missing (unbounded)", async () => {
    mountStatus = NO_VERDICT;
    await render();
    expect(q("#signin-target-line")).toBeNull();
    expect(q("#signin-target-reason")).toBeNull();
  });

  it("shows no line when the mount read is rejected", async () => {
    mountStatus = new Error("ipc down");
    await render();
    expect(q("#signin-target-line")).toBeNull();
  });

  it("shows no line while the mount read is pending", async () => {
    mountStatus = new Promise(() => {});
    await render();
    expect(q("#signin-target-line")).toBeNull();
  });

  it("shows no line when the mount read is settings-faulted", async () => {
    mountStatus = FAULTED;
    await render();
    expect(q("#signin-target-line")).toBeNull();
    expect(q("#signin-target-reason")).toBeNull();
  });

  it("while a click's sign-in is in flight, names the target that click decided; after it settles, the re-read status", async () => {
    // The line first names the saved remote; the click's own read answers
    // machine-local, so the gate signs in to production and, while that
    // sign-in runs, the line names production.
    let finishSignIn!: (v: unknown) => void;
    signInReply = new Promise((r) => {
      finishSignIn = r;
    });
    mountStatus = REMOTE;
    statusReplies = [MACHINE_LOCAL];
    await render();
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to backend.example.com");
    await click('[data-testid="cognito-sign-in"]');
    expect(clickReads()).toHaveLength(1);
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to api.qontinui.io");
    expect(q("#signin-target-reason")!.textContent).toBe(
      "The saved backend URL is machine-local, and this first-run sign-in screen does not use machine-local backends.",
    );
    expect(calls("cognito_sign_in")).toHaveLength(1);
    expect((calls("cognito_sign_in")[0][1] as { backendUrl: string }).backendUrl).toBe(
      "https://api.qontinui.io",
    );
    await act(async () =>
      finishSignIn({ userId: "u", email: null, tenantId: null, deviceId: "d" }),
    );
    await settle();
    // `finalize_signed_in` wrote production back; the settle re-read sees it.
    expect(settleReads()).toHaveLength(1);
    expect(clickReads()).toHaveLength(1);
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to api.qontinui.io");
    expect(q("#signin-target-reason")).toBeNull();
  });

  it("shows no line while the click's own status read is pending", async () => {
    mountStatus = REMOTE;
    statusReplies = [new Promise(() => {})];
    await render();
    expect(q("#signin-target-line")).not.toBeNull();
    await click('[data-testid="cognito-sign-in"]');
    expect(q('[data-testid="cognito-sign-in"]')).not.toBeNull();
    // Busy, with no decision yet: the line names nothing it cannot back.
    expect(clickReads()).toHaveLength(1);
    expect(q("#signin-target-line")).toBeNull();
    expect(q("#signin-target-reason")).toBeNull();
    expect(calls("cognito_sign_in")).toHaveLength(0);
  });

  it("shows no line from a sign-in settling until its settle re-read answers", async () => {
    // The status changed between mount and click: the pre-sign-in status
    // (backend.example.com) must not be shown once the sign-in settles.
    let answerSettle!: (v: unknown) => void;
    settleReply = new Promise((r) => {
      answerSettle = r;
    });
    mountStatus = REMOTE;
    statusReplies = [MACHINE_LOCAL];
    await render();
    await click('[data-testid="cognito-sign-in"]');
    expect(calls("cognito_sign_in")).toHaveLength(1);
    expect(settleReads()).toHaveLength(1);
    expect(q("#signin-target-line")).toBeNull();
    expect(q("#signin-target-reason")).toBeNull();
    await act(async () => answerSettle(savedRemote("https://api.qontinui.io")));
    await settle();
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to api.qontinui.io");
    expect(q("#signin-target-reason")).toBeNull();
  });

  it("hides the line when the click's decision is unbounded: the fallback notice alone speaks", async () => {
    mountStatus = REMOTE;
    statusReplies = [NO_VERDICT];
    await render();
    expect(q("#signin-target-line")).not.toBeNull();
    await click('[data-testid="cognito-sign-in"]');
    expect(clickReads()).toHaveLength(1);
    expect(q("#signin-fallback-notice")).not.toBeNull();
    expect(q("#signin-target-line")).toBeNull();
    expect(q("#signin-target-reason")).toBeNull();
    expect(calls("cognito_sign_in")).toHaveLength(0);
    // A withheld click ran no sign-in: no settle re-read.
    expect(settleReads()).toHaveLength(0);
  });

  it("after a failed sign-in, a web-integration-changed re-read drives the line again", async () => {
    signInReply = new Error("sign-in failed");
    mountStatus = REMOTE;
    statusReplies = [REMOTE];
    await render();
    await click('[data-testid="cognito-sign-in"]');
    expect(q("#login-error")).not.toBeNull();
    expect(settleReads()).toHaveLength(1);
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to backend.example.com");
    await fireWebIntegrationChanged(OTHER_REMOTE);
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to other.example.com");
    expect(clickReads()).toHaveLength(1);
    expect(readLog.filter((phase) => phase === "event")).toHaveLength(1);
  });

  it("an unbounded click then 'Sign in to api.qontinui.io': no line while held or running, then the re-read status", async () => {
    let finishSignIn!: (v: unknown) => void;
    signInReply = new Promise((r) => {
      finishSignIn = r;
    });
    mountStatus = REMOTE;
    statusReplies = [NO_VERDICT];
    await render();
    await click('[data-testid="cognito-sign-in"]');
    expect(q("#signin-fallback-notice")).not.toBeNull();
    expect(q("#signin-target-line")).toBeNull();
    await click("#signin-fallback-production");
    expect(q("#signin-fallback-notice")).toBeNull();
    // The held sign-in runs to a target this line was not told: no line.
    expect(q("#signin-target-line")).toBeNull();
    await act(async () =>
      finishSignIn({ userId: "u", email: null, tenantId: null, deviceId: "d" }),
    );
    await settle();
    expect(calls("cognito_sign_in")[0][1]).toEqual({
      backendUrl: "https://api.qontinui.io",
      identityProvider: undefined,
    });
    // The held sign-in settled: one re-read, which sees production written back.
    expect(releaseReads()).toHaveLength(0);
    expect(settleReads()).toHaveLength(1);
    expect(clickReads()).toHaveLength(1);
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to api.qontinui.io");
    expect(q("#signin-target-reason")).toBeNull();
    await fireWebIntegrationChanged(OTHER_REMOTE);
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to other.example.com");
  });

  it("the password path drives the line while in flight, and leaves no stale line afterwards", async () => {
    let finishSignIn!: (v: unknown) => void;
    signInReply = new Promise((r) => {
      finishSignIn = r;
    });
    mountStatus = REMOTE;
    statusReplies = [MACHINE_LOCAL];
    await render();
    await submitPassword();
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to api.qontinui.io");
    expect(q("#signin-target-reason")).not.toBeNull();
    expect((calls("cognito_sign_in_password")[0][1] as { backendUrl: string }).backendUrl).toBe(
      "https://api.qontinui.io",
    );
    await act(async () =>
      finishSignIn({ userId: "u", email: null, tenantId: null, deviceId: "d" }),
    );
    await settle();
    expect(settleReads()).toHaveLength(1);
    expect(clickReads()).toHaveLength(1);
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to api.qontinui.io");
    expect(q("#signin-target-reason")).toBeNull();
  });

  it("'Retry and sign in' from the notice re-reads once when its sign-in settles", async () => {
    statusReplies = [new Error("ipc down"), new Error("ipc down"), MACHINE_LOCAL];
    mountStatus = REMOTE;
    await render();
    await click('[data-testid="cognito-sign-in"]');
    expect(q("#signin-target-line")).toBeNull();
    await click("#signin-fallback-retry");
    expect(clickReads()).toHaveLength(3);
    expect(releaseReads()).toHaveLength(0);
    expect(settleReads()).toHaveLength(1);
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to api.qontinui.io");
  });

  it("an edit that drops a held password sign-in re-reads once, with no line until that read answers", async () => {
    let answerRelease!: (v: unknown) => void;
    releaseReply = new Promise((r) => {
      answerRelease = r;
    });
    mountStatus = REMOTE;
    statusReplies = [new Error("ipc down"), new Error("ipc down")];
    await render();
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to backend.example.com");
    await submitPassword("op@example.test", "hunter2");
    expect(clickReads()).toHaveLength(2);
    expect(q("#signin-fallback-notice")).not.toBeNull();
    expect(q("#signin-target-line")).toBeNull();
    typeInto("#password", "hunter3");
    await settle();
    // The hold dropped without a run: one re-read, and no line while it is pending.
    expect(q("#signin-fallback-notice")).toBeNull();
    expect(releaseReads()).toHaveLength(1);
    expect(settleReads()).toHaveLength(0);
    expect(clickReads()).toHaveLength(2);
    expect(q("#signin-target-line")).toBeNull();
    expect(q("#signin-target-reason")).toBeNull();
    await act(async () => answerRelease(OTHER_REMOTE));
    await settle();
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to other.example.com");
    // Further edits with no hold re-read nothing.
    typeInto("#password", "hunter4");
    await settle();
    expect(releaseReads()).toHaveLength(1);
    expect(calls("cognito_sign_in_password")).toHaveLength(0);
  });
});
