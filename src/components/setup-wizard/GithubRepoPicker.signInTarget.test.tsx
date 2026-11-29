// @vitest-environment jsdom
/**
 * The setup wizard's GitHub step "Sign in to Qontinui", entered through the
 * REAL picker in its signed_out view (React 19 `createRoot` + `act`, the
 * `LoginScreen.signInTarget.test.tsx` pattern) with `invoke`, the event bus and
 * the dialog/opener plugins mocked. The picker is a "gate" surface: an
 * UNBOUNDED sign-in target starts no `cognito_sign_in`; `SignInButton` renders
 * the SignInFallbackNotice, and only its production button sends production.
 *
 * `SignInButton` also reads the status ONCE when it mounts
 * (`useSavedBackendStatus`) for its display-only "Signs in to" line, and again
 * on each `web-integration-changed`. Those reads are answered by `mountStatus`
 * and `fireWebIntegrationChanged`'s reply, never from the click-time
 * `statusReplies` queue, and the click-time read counts (`clickReads()`)
 * exclude them.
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
/** Which phase issued each `get_web_integration_status` read. */
let readLog: ("mount" | "event" | "click")[];
/** The reply to `cognito_sign_in`; `undefined` answers success. An Error
 *  rejects, a Promise is returned as-is. */
let signInReply: unknown;

function replyOf(reply: unknown): Promise<unknown> {
  if (reply instanceof Promise) return reply;
  return reply instanceof Error ? Promise.reject(reply) : Promise.resolve(reply);
}

/** Answer a status read by the phase that issued it: mount reads get
 *  `mountStatus`, event re-reads `eventReply`, and only click-time reads draw
 *  on `statusReplies` — so neither of the first two can consume a queued reply. */
function routedRead(): Promise<unknown> {
  if (!mounted) {
    readLog.push("mount");
    return replyOf(mountStatus);
  }
  if (inEvent) {
    readLog.push("event");
    return replyOf(eventReply);
  }
  readLog.push("click");
  return replyOf(statusReplies.length > 0 ? statusReplies.shift() : REMOTE);
}

beforeEach(() => {
  statusReplies = [];
  mountStatus = REMOTE;
  mounted = false;
  eventReply = undefined;
  inEvent = false;
  readLog = [];
  signInReply = undefined;
  listeners.clear();
  invokeMock.mockReset();
  invokeMock.mockImplementation((cmd: string) => {
    switch (cmd) {
      case "github_list_repos":
        return Promise.resolve({ signed_in: false, connected: false, repos: [] });
      case "get_web_integration_status":
        return routedRead();
      case "cognito_sign_in":
        if (signInReply !== undefined) return replyOf(signInReply);
        return Promise.resolve({ userId: "u", email: null, tenantId: null, deviceId: "d" });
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

/** `get_web_integration_status` reads the click path issued. */
function clickReads() {
  return readLog.filter((phase) => phase === "click");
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
  // The mount issues exactly one status read — SignInButton's hook.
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

  it("while a click's sign-in is in flight, names the target that click decided; after it settles, the live status again", async () => {
    let finishSignIn!: (v: unknown) => void;
    signInReply = new Promise((r) => {
      finishSignIn = r;
    });
    mountStatus = REMOTE;
    statusReplies = [MACHINE_LOCAL];
    await mount();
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
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to backend.example.com");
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
  });

  it("after a failed sign-in, a web-integration-changed re-read drives the line again", async () => {
    signInReply = new Error("sign-in failed");
    mountStatus = REMOTE;
    statusReplies = [REMOTE];
    await mount();
    await click(SIGN_IN);
    expect(host.textContent).toContain("sign-in failed");
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to backend.example.com");
    await fireWebIntegrationChanged(OTHER_REMOTE);
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to other.example.com");
    expect(clickReads()).toHaveLength(1);
    expect(readLog.filter((phase) => phase === "event")).toHaveLength(1);
  });

  it("an unbounded click then 'Sign in to api.qontinui.io': no line while held or running, then the live status", async () => {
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
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to backend.example.com");
    await fireWebIntegrationChanged(OTHER_REMOTE);
    expect(q("#signin-target-line")!.textContent).toBe("Signs in to other.example.com");
  });
});
