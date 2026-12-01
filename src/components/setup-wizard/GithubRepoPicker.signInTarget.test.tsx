// @vitest-environment jsdom
/**
 * The setup wizard's GitHub step "Sign in to Qontinui", entered through the
 * REAL picker in its signed_out view (React 19 `createRoot` + `act`, the
 * `LoginScreen.signInTarget.test.tsx` pattern) with `invoke`, the event bus and
 * the dialog/opener plugins mocked. The picker is a "gate" surface: an
 * UNBOUNDED sign-in target starts no `cognito_sign_in`; `SignInButton` renders
 * the SignInFallbackNotice, and only its production button sends production.
 *
 * The picker also reads the status itself (`useSavedBackendStatus`, owned by
 * GithubRepoPicker and passed to `SignInButton` for its display-only "Signs in
 * to" line): ONCE when it mounts, again on each `web-integration-changed`, and
 * once each time a sign-in settles. Those reads are answered by `mountStatus`,
 * `fireWebIntegrationChanged`'s reply and the settle reply, never from the
 * click-time `statusReplies` queue, and the click-time read counts
 * (`clickReads()`) exclude them. A remount of `SignInButton` issues no read;
 * a read from a hook mounted after `mount()` is logged as `remount`.
 */

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invokeMock = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args),
}));
/** The handlers `listen` registered, by event, so a test can fire one; and
 *  how many times a hook subscribed — each hook mount subscribes once, right
 *  after issuing its mount read. */
const listeners = vi.hoisted(() => new Map<string, (event: unknown) => void>());
const subscriptions = vi.hoisted(() => ({ count: 0 }));
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn((event: string, handler: (event: unknown) => void) => {
    listeners.set(event, handler);
    subscriptions.count += 1;
    return Promise.resolve(() => {});
  }),
}));
vi.mock("@tauri-apps/plugin-dialog", () => ({ open: vi.fn() }));
vi.mock("@tauri-apps/plugin-opener", () => ({ openUrl: vi.fn() }));

import { GithubRepoPicker } from "./GithubRepoPicker";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const REMOTE = {
  backendUrl: "https://backend.example.com",
  settingsFault: null,
  backendUrlMachineLocal: false,
  backendUrlRefused: false,
};
const FAULTED = { ...REMOTE, settingsFault: { path: "settings.json", error: "bad" } };
const NO_VERDICT = { backendUrl: "https://backend.example.com", settingsFault: null };

/** A pending sign-in whose browser failed to launch: PendingSignInNotice shows
 *  it at once WHILE active, so a stuck `signingIn` would be visible. */
const PENDING_NO_BROWSER = {
  attemptId: 1,
  authorizeUrl: "https://auth.example.test/authorize",
  browserLaunchError: "no browser",
  callbackPort: 53682,
  startedAtUnix: 0,
};

let host: HTMLDivElement;
let root: Root;
/** Per-read replies for `get_web_integration_status`, consumed in order; an
 *  Error rejects, a Promise is returned as-is, and an empty queue answers REMOTE. */
let statusReplies: unknown[];
/** The reply to reads issued during mount (the "Signs in to" line's read);
 *  same encoding as `statusReplies`. */
let mountStatus: unknown;
/** True once the picker has mounted: reads from then on are click-time reads
 *  unless a `web-integration-changed` event issued them. */
let mounted: boolean;
/** The reply to the hook's re-read that `fireWebIntegrationChanged` issues. */
let eventReply: unknown;
let inEvent: boolean;
type ReadPhase = "mount" | "remount" | "event" | "click" | "settle";
/** Which phase issued each `get_web_integration_status` read ("pending" until
 *  the read is classified, one microtask after it is issued). */
let readLog: (ReadPhase | "pending")[];
/** The reply to `cognito_sign_in`; `undefined` answers success. An Error
 *  rejects, a Promise is returned as-is. */
let signInReply: unknown;
/** Sign-ins that have settled and whose post-settle re-read has not been
 *  issued yet; the next click-or-settle read is that re-read. */
let settlesPending: number;
/** The last sign-in's target and outcome, for the default settle reply. */
let lastSignIn: { backendUrl: string; ok: boolean } | null;
/** The reply to the post-settle re-read; `undefined` answers what the runner
 *  would now hold: the URL a successful sign-in wrote back (`finalize_signed_in`),
 *  or the mount status after a failed one. */
let settleReply: unknown;
/** Replies to `github_list_repos` after the first, in order; empty answers
 *  signed-out. A Promise is returned as-is, so a test can hold the
 *  post-sign-in reload — and with it the picker's loading → ready toggle. */
let repoReplies: unknown[];

const SIGNED_OUT_REPOS = { signed_in: false, connected: false, repos: [] };
const SIGNED_IN = { userId: "u", email: null, tenantId: null, deviceId: "d" };

function replyOf(reply: unknown): Promise<unknown> {
  if (reply instanceof Promise) return reply;
  return reply instanceof Error ? Promise.reject(reply) : Promise.resolve(reply);
}

/** Answer a status read by the phase that issued it, so only click-time reads
 *  draw on `statusReplies`:
 *    - `mount` — before `mount()` finished: `mountStatus`.
 *    - `remount` — a hook that mounted AFTER `mount()` (it subscribes right
 *      after its read, which is why classification waits one microtask):
 *      `mountStatus`. Never a click read, never a queued reply.
 *    - `event` — issued by `fireWebIntegrationChanged`: `eventReply`.
 *    - `settle` — the re-read after a settled sign-in: `settleReply`.
 *    - `click` — everything else: `statusReplies`. */
function routedRead(): Promise<unknown> {
  const wasMounted = mounted;
  const eventRead = inEvent;
  const subscriptionsAtRead = subscriptions.count;
  const index = readLog.push("pending") - 1;
  return Promise.resolve().then(() => {
    let phase: ReadPhase;
    let reply: unknown;
    if (!wasMounted) {
      phase = "mount";
      reply = mountStatus;
    } else if (subscriptions.count > subscriptionsAtRead) {
      phase = "remount";
      reply = mountStatus;
    } else if (eventRead) {
      phase = "event";
      reply = eventReply;
    } else if (settlesPending > 0) {
      settlesPending -= 1;
      phase = "settle";
      reply = settleReply !== undefined ? settleReply : defaultSettleReply();
    } else {
      phase = "click";
      reply = statusReplies.length > 0 ? statusReplies.shift() : REMOTE;
    }
    readLog[index] = phase;
    return replyOf(reply);
  });
}

function defaultSettleReply(): unknown {
  if (lastSignIn?.ok) {
    return {
      backendUrl: lastSignIn.backendUrl,
      settingsFault: null,
      backendUrlMachineLocal: false,
      backendUrlRefused: false,
    };
  }
  return mountStatus;
}

/** Answer `cognito_sign_in` with `signInReply` (default: success), recording
 *  the settle so the next read routes to "settle". */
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

/** Hold the next `github_list_repos` reply; resolve it (signed-out) later. */
function holdNextRepoReload(): () => void {
  let release!: () => void;
  repoReplies.push(
    new Promise((r) => {
      release = () => r(SIGNED_OUT_REPOS);
    }),
  );
  return release;
}

beforeEach(() => {
  statusReplies = [];
  mountStatus = REMOTE;
  mounted = false;
  eventReply = undefined;
  inEvent = false;
  readLog = [];
  signInReply = undefined;
  settlesPending = 0;
  lastSignIn = null;
  settleReply = undefined;
  repoReplies = [];
  listeners.clear();
  subscriptions.count = 0;
  invokeMock.mockReset();
  invokeMock.mockImplementation((cmd: string, args?: unknown) => {
    switch (cmd) {
      case "github_list_repos":
        if (!mounted || repoReplies.length === 0) return Promise.resolve(SIGNED_OUT_REPOS);
        return replyOf(repoReplies.shift());
      case "get_web_integration_status":
        return routedRead();
      case "cognito_sign_in":
        return answerSignIn(args);
      case "cognito_pending_sign_in":
        return Promise.resolve(PENDING_NO_BROWSER);
      default:
        return Promise.resolve(undefined);
    }
  });
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
});

afterEach(() => {
  act(() => root.unmount());
  host.remove();
});

function calls(cmd: string) {
  return invokeMock.mock.calls.filter(([c]) => c === cmd);
}

/** `get_web_integration_status` reads of one phase. */
function readsOf(phase: ReadPhase) {
  return readLog.filter((p) => p === phase);
}

/** `get_web_integration_status` reads the click path issued. */
function clickReads() {
  return readsOf("click");
}

const q = <T extends Element = HTMLElement>(sel: string) => host.querySelector<T>(sel);

async function settle() {
  for (let i = 0; i < 4; i++) await act(async () => {});
}

async function mount() {
  await act(async () => {
    root.render(<GithubRepoPicker onProjectsCloned={() => {}} />);
  });
  await settle();
  expect(q('[data-testid="wizard-github-sign-in"]')).not.toBeNull();
  mounted = true;
  // The mount issues exactly one status read — the picker's own hook.
  expect(readLog).toEqual(["mount"]);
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

async function click(sel: string) {
  const el = q<HTMLButtonElement>(sel);
  expect(el).not.toBeNull();
  expect(el!.disabled).toBe(false);
  await act(async () => {
    el!.click();
  });
  await settle();
}

const SIGN_IN = '[data-testid="wizard-github-sign-in"]';

describe("GithubRepoPicker sign-in target (gate surface)", () => {
  it("signs in to a saved remote backend the build dials", async () => {
    await mount();
    await click(SIGN_IN);
    expect(clickReads()).toHaveLength(1);
    expect(calls("cognito_sign_in")).toEqual([
      ["cognito_sign_in", { backendUrl: "https://backend.example.com" }],
    ]);
    expect(q("#signin-fallback-notice")).toBeNull();
  });

  it("withholds after a rejected read and its re-read: notice shown, no cognito_sign_in, no 'Opening browser…' and no pending notice", async () => {
    statusReplies = [new Error("ipc down"), new Error("ipc down")];
    await mount();
    await click(SIGN_IN);
    expect(clickReads()).toHaveLength(2);
    expect(calls("cognito_sign_in")).toHaveLength(0);
    expect(q("#signin-fallback-notice")).not.toBeNull();
    expect(q("#signin-fallback-production")!.textContent).toBe("Sign in to api.qontinui.io");
    expect(q("#signin-fallback-effect")!.textContent).toBe(
      "This signs in to production and, if the runner's settings are readable, sets its backend to production.",
    );
    expect(q("#signin-fallback-retry")!.textContent).toBe("Retry and sign in");
    // `signingIn` was cleared on the withhold arm.
    expect(host.textContent).not.toContain("Opening browser…");
    expect(host.textContent).not.toContain("No browser to use?");
    // Rendered once, from inside SignInButton.
    expect(host.querySelectorAll("#signin-fallback-notice")).toHaveLength(1);
  });

  it("'Sign in to api.qontinui.io' signs in against production", async () => {
    statusReplies = [new Error("ipc down"), new Error("ipc down")];
    await mount();
    await click(SIGN_IN);
    await click("#signin-fallback-production");
    expect(calls("cognito_sign_in")).toEqual([
      ["cognito_sign_in", { backendUrl: "https://api.qontinui.io" }],
    ]);
    expect(clickReads()).toHaveLength(2);
  });

  it("a rejected read whose automatic re-read succeeds shows no notice and signs in to the saved remote", async () => {
    statusReplies = [new Error("ipc down"), REMOTE];
    await mount();
    await click(SIGN_IN);
    expect(q("#signin-fallback-notice")).toBeNull();
    expect(calls("cognito_sign_in")).toEqual([
      ["cognito_sign_in", { backendUrl: "https://backend.example.com" }],
    ]);
  });

  it("a persistent settingsFault shows the notice with the fault's effect line", async () => {
    statusReplies = [FAULTED, FAULTED];
    await mount();
    await click(SIGN_IN);
    expect(calls("cognito_sign_in")).toHaveLength(0);
    expect(q("#signin-fallback-effect")!.textContent).toBe(
      "This signs in to production. The runner's saved backend can't be changed while its settings are unreadable.",
    );
    expect(q("#signin-fallback-retry")).not.toBeNull();
  });

  it("a missing verdict shows the notice with no Retry, after exactly one status read", async () => {
    statusReplies = [NO_VERDICT];
    await mount();
    await click(SIGN_IN);
    expect(clickReads()).toHaveLength(1);
    expect(calls("cognito_sign_in")).toHaveLength(0);
    expect(q("#signin-fallback-notice")).not.toBeNull();
    expect(q("#signin-fallback-retry")).toBeNull();
  });

  it("'Retry and sign in' issues ONE read and, now bounded, signs in to the saved target", async () => {
    let resolveRead!: (v: unknown) => void;
    statusReplies = [
      new Error("ipc down"),
      new Error("ipc down"),
      new Promise((r) => {
        resolveRead = r;
      }),
    ];
    await mount();
    await click(SIGN_IN);
    await click("#signin-fallback-retry");
    expect(q("#signin-fallback-retry")!.textContent).toBe("Reading…");
    expect(q<HTMLButtonElement>("#signin-fallback-retry")!.disabled).toBe(true);
    await act(async () => resolveRead(REMOTE));
    await settle();
    expect(clickReads()).toHaveLength(3);
    expect(calls("cognito_sign_in")).toEqual([
      ["cognito_sign_in", { backendUrl: "https://backend.example.com" }],
    ]);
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

describe("GithubRepoPicker 'Signs in to' line (gate surface)", () => {
  it("names the saved remote host, with no reason line", async () => {
    mountStatus = REMOTE;
    await mount();
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to backend.example.com");
    expect(q("#signin-target-reason")).toBeNull();
    // Rendered once, from inside SignInButton.
    expect(host.querySelectorAll("#signin-target-line")).toHaveLength(1);
  });

  it("names production, with the reason, when nothing is saved", async () => {
    mountStatus = NOTHING_SAVED;
    await mount();
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to api.qontinui.io");
    expect(q("#signin-target-reason")!.textContent).toBe("No backend URL is saved.");
  });

  it("names production, with the reason, when the saved URL is machine-local on this gate screen", async () => {
    mountStatus = MACHINE_LOCAL;
    await mount();
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to api.qontinui.io");
    expect(q("#signin-target-reason")!.textContent).toBe(
      "The saved backend URL is machine-local, and this first-run sign-in screen does not use machine-local backends.",
    );
  });

  it("shows no line when the runner's verdict is missing (unbounded)", async () => {
    mountStatus = NO_VERDICT;
    await mount();
    expect(q("#signin-target-line")).toBeNull();
    expect(q("#signin-target-reason")).toBeNull();
  });

  it("shows no line when the mount read is rejected", async () => {
    mountStatus = new Error("ipc down");
    await mount();
    expect(q("#signin-target-line")).toBeNull();
  });

  it("shows no line while the mount read is pending", async () => {
    mountStatus = new Promise(() => {});
    await mount();
    expect(q("#signin-target-line")).toBeNull();
  });

  it("shows no line when the mount read is settings-faulted", async () => {
    mountStatus = FAULTED;
    await mount();
    expect(q("#signin-target-line")).toBeNull();
    expect(q("#signin-target-reason")).toBeNull();
  });

  it("while a click's sign-in is in flight, names the target that click decided; after it settles, the re-read status", async () => {
    let finishSignIn!: (v: unknown) => void;
    signInReply = new Promise((r) => {
      finishSignIn = r;
    });
    mountStatus = REMOTE;
    statusReplies = [MACHINE_LOCAL];
    await mount();
    const releaseRepos = holdNextRepoReload();
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to backend.example.com");
    await click(SIGN_IN);
    expect(clickReads()).toHaveLength(1);
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to api.qontinui.io");
    expect(q("#signin-target-reason")!.textContent).toBe(
      "The saved backend URL is machine-local, and this first-run sign-in screen does not use machine-local backends.",
    );
    expect(calls("cognito_sign_in")).toEqual([
      ["cognito_sign_in", { backendUrl: "https://api.qontinui.io" }],
    ]);
    await act(async () =>
      finishSignIn({ userId: "u", email: null, tenantId: null, deviceId: "d" }),
    );
    await settle();
    // The post-sign-in reload holds the picker in "loading": SignInButton is gone.
    expect(q(SIGN_IN)).toBeNull();
    expect(readsOf("settle")).toHaveLength(0);
    await act(async () => releaseRepos());
    await settle();
    // Back in signed_out, SignInButton remounted; the status re-read once on
    // settle and saw production written back. The remount issued no read.
    expect(q(SIGN_IN)).not.toBeNull();
    expect(readsOf("settle")).toHaveLength(1);
    expect(readsOf("remount")).toHaveLength(0);
    expect(clickReads()).toHaveLength(1);
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to api.qontinui.io");
    expect(q("#signin-target-reason")).toBeNull();
  });

  it("shows no line while the click's own status read is pending", async () => {
    mountStatus = REMOTE;
    statusReplies = [new Promise(() => {})];
    await mount();
    expect(q("#signin-target-line")).not.toBeNull();
    await click(SIGN_IN);
    expect(q(SIGN_IN)).not.toBeNull();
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
    await mount();
    await click(SIGN_IN);
    expect(calls("cognito_sign_in")).toHaveLength(1);
    expect(readsOf("settle")).toHaveLength(1);
    expect(q("#signin-target-line")).toBeNull();
    expect(q("#signin-target-reason")).toBeNull();
    await act(async () =>
      answerSettle({
        backendUrl: "https://api.qontinui.io",
        settingsFault: null,
        backendUrlMachineLocal: false,
        backendUrlRefused: false,
      }),
    );
    await settle();
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to api.qontinui.io");
    expect(q("#signin-target-reason")).toBeNull();
  });

  it("hides the line when the click's decision is unbounded: the fallback notice alone speaks", async () => {
    mountStatus = REMOTE;
    statusReplies = [NO_VERDICT];
    await mount();
    expect(q("#signin-target-line")).not.toBeNull();
    await click(SIGN_IN);
    expect(clickReads()).toHaveLength(1);
    expect(q("#signin-fallback-notice")).not.toBeNull();
    expect(q("#signin-target-line")).toBeNull();
    expect(q("#signin-target-reason")).toBeNull();
    expect(calls("cognito_sign_in")).toHaveLength(0);
    // A withheld click ran no sign-in: no settle re-read.
    expect(readsOf("settle")).toHaveLength(0);
  });

  it("after a failed sign-in, a web-integration-changed re-read drives the line again", async () => {
    signInReply = new Error("sign-in failed");
    mountStatus = REMOTE;
    statusReplies = [REMOTE];
    await mount();
    await click(SIGN_IN);
    expect(host.textContent).toContain("sign-in failed");
    expect(readsOf("settle")).toHaveLength(1);
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to backend.example.com");
    await fireWebIntegrationChanged(OTHER_REMOTE);
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to other.example.com");
    expect(clickReads()).toHaveLength(1);
    expect(readsOf("event")).toHaveLength(1);
  });

  it("an unbounded click then 'Sign in to api.qontinui.io': no line while held or running, then the re-read status", async () => {
    let finishSignIn!: (v: unknown) => void;
    signInReply = new Promise((r) => {
      finishSignIn = r;
    });
    mountStatus = REMOTE;
    statusReplies = [NO_VERDICT];
    await mount();
    await click(SIGN_IN);
    expect(q("#signin-fallback-notice")).not.toBeNull();
    expect(q("#signin-target-line")).toBeNull();
    const releaseRepos = holdNextRepoReload();
    await click("#signin-fallback-production");
    expect(q("#signin-fallback-notice")).toBeNull();
    // The held sign-in runs to a target this line was not told: no line.
    expect(q("#signin-target-line")).toBeNull();
    await act(async () =>
      finishSignIn({ userId: "u", email: null, tenantId: null, deviceId: "d" }),
    );
    await settle();
    expect(calls("cognito_sign_in")).toEqual([
      ["cognito_sign_in", { backendUrl: "https://api.qontinui.io" }],
    ]);
    await act(async () => releaseRepos());
    await settle();
    expect(readsOf("settle")).toHaveLength(1);
    expect(readsOf("remount")).toHaveLength(0);
    expect(clickReads()).toHaveLength(1);
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to api.qontinui.io");
    expect(q("#signin-target-reason")).toBeNull();
    await fireWebIntegrationChanged(OTHER_REMOTE);
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to other.example.com");
  });

  it("'Retry and sign in' from the notice re-reads once when its sign-in settles", async () => {
    mountStatus = REMOTE;
    statusReplies = [new Error("ipc down"), new Error("ipc down"), MACHINE_LOCAL];
    await mount();
    await click(SIGN_IN);
    expect(q("#signin-target-line")).toBeNull();
    const releaseRepos = holdNextRepoReload();
    await click("#signin-fallback-retry");
    await act(async () => releaseRepos());
    await settle();
    expect(clickReads()).toHaveLength(3);
    expect(readsOf("settle")).toHaveLength(1);
    expect(readsOf("remount")).toHaveLength(0);
    expect(calls("cognito_sign_in")).toEqual([
      ["cognito_sign_in", { backendUrl: "https://api.qontinui.io" }],
    ]);
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to api.qontinui.io");
  });
});
