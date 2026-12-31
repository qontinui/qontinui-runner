// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { showRunnerError } from "@/lib/show-runner-error";
import type { RunnerError, RunnerErrorList } from "./runnerErrorsHelpers";

const { invoke, fetched, openUrl } = vi.hoisted(() => ({
  invoke: vi.fn(),
  fetched: vi.fn(),
  openUrl: vi.fn(),
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@tauri-apps/api/event", () => ({ listen: () => Promise.resolve(() => {}) }));
vi.mock("@tauri-apps/plugin-opener", () => ({ openUrl }));
vi.mock("@/lib/runner-api", () => ({ useApiBase: () => "http://runner", tracedFetch: fetched }));

import { RunnerErrorsSettings } from "./RunnerErrorsSettings";

const ago = (ms: number) => new Date(Date.now() - ms).toISOString();
const DAY = 86_400_000;

const entry = (sig: string, fields: Partial<RunnerError> = {}): RunnerError => ({
  sig: sig.repeat(16),
  source: "log",
  class: "defect",
  about: null,
  target: "qontinui_runner::commands::auth",
  file: "src-tauri/src/commands/auth.rs",
  facts: {},
  more: false,
  text: `text of ${sig}\nsecond line of ${sig}`,
  seen: {
    count: 3,
    days: [ago(0).slice(0, 10)],
    first_seen: ago(DAY),
    last_seen: ago(60_000),
    line: 1,
    build: { version: "1.0.13", commit: "4101fb1305cc", id: "x", clean: true },
  },
  sendable: null,
  undecided: null,
  refused: null,
  reported_at: null,
  answer: null,
  answered_at: null,
  fix_failed: null,
  fixed_since: null,
  issue_opened_at: null,
  state: "waiting",
  quiet_until: null,
  standing_unknown: false,
  part: "Sign-in and tokens",
  met: null,
  ...fields,
});

const answer = (fields: Partial<RunnerErrorList> = {}): RunnerErrorList => ({
  capturing: true,
  trouble: null,
  recording_since: ago(20 * DAY),
  last_ran_at: ago(0),
  dropped: 0,
  last_error_at: ago(60_000),
  version: "1.0.13",
  started_at: ago(DAY / 2),
  sending: { hold: null, detail: null, clean_build: true },
  coord: {
    read_at: ago(0),
    status: {
      as_of: ago(0),
      errors: [],
      session: null,
      not_starting: null,
      failed_start: null,
      ended_without_answer: 0,
      unread: [],
    },
  },
  restarted: null,
  left_out: null,
  unclean_end: null,
  critical_disks: [],
  entries: [],
  ...fields,
});
const external = (fields: Partial<RunnerErrorList> = {}) =>
  answer({
    sending: { hold: "not_ours", detail: null, clean_build: true },
    coord: null,
    ...fields,
  });

let host: HTMLDivElement;
let root: Root;
let served: () => { ok: boolean; status: number; body: unknown };
let reported: unknown;
const log = vi.fn();

const text = () => host.textContent ?? "";
const button = (name: string) => {
  const found = [...host.querySelectorAll("button")].find((b) => b.textContent?.includes(name));
  if (!found) throw new Error(`no button "${name}" in: ${text()}`);
  return found;
};
const click = (name: string) => act(async () => button(name).click());
const settle = () => act(async () => vi.advanceTimersByTimeAsync(1));

async function show(list: RunnerErrorList) {
  served = () => ({ ok: true, status: 200, body: list });
  await act(async () => root.render(<RunnerErrorsSettings onLog={log} />));
  await settle();
}

beforeEach(() => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  openUrl.mockReset().mockResolvedValue(undefined);
  invoke.mockReset().mockImplementation(async (command: string) => {
    if (command === "get_web_frontend_origin") return "https://web/";
    if (command === "check_for_updates") return { success: true, data: { available: false } };
    if (command === "get_global_log_sources") return { success: true, data: { sources: [] } };
    return null;
  });
  fetched.mockReset().mockImplementation(async (url: string, init?: { method: string }) => {
    if (url.endsWith("/health")) return { ok: true, json: async () => ({ data: {} }) };
    if (init?.method === "POST") return { ok: true, status: 200, json: async () => reported };
    const { ok, status, body } = served();
    return { ok, status, json: async () => body };
  });
  host = document.body.appendChild(document.createElement("div"));
  root = createRoot(host);
});

afterEach(async () => {
  await act(async () => root.unmount());
  host.remove();
  vi.useRealTimers();
});

const heldBack = (sig: string) => entry(sig, { state: "counting", sendable: entry(sig).seen });

describe("Runner Errors", () => {
  it("looks different in every state it can be in", async () => {
    const held = { hold: "telemetry_off", detail: null, clean_build: true };
    const failed = { capturing: false, trouble: { failed: "no space" } };
    const states: [string, RunnerErrorList][] = [
      ["Nothing logged yet", answer()],
      ["has not recorded its errors", answer({ capturing: false })],
      ["cannot keep its list of errors: no space", answer(failed)],
      ["7 error lines of the last 7 days could not be recorded", answer({ dropped: 7 })],
      ["The list was started anew", answer({ restarted: { at: ago(DAY), reason: "x" } })],
      ["has not been known since", answer({ coord: { ...answer().coord!, read_at: ago(DAY) } })],
      ["Telemetry is off for this computer", answer({ sending: held })],
      ["Nobody is asked to look at these errors unless you report them.", external()],
    ];
    for (const [sentence, list] of states) {
      await show(list);
      expect(text(), sentence).toContain(sentence);
      const settled = list.capturing && list.coord?.read_at !== ago(DAY);
      if (sentence !== states[0][0] && !settled) {
        expect(text(), sentence).not.toContain("Nothing logged yet");
        expect(text(), sentence).not.toContain("Nothing here needs you");
      }
      const others = states.filter(([other]) => other !== sentence && other !== states[0][0]);
      for (const [other] of others) expect(text(), sentence).not.toContain(other);
      await act(async () => root.render(null));
    }
  });

  it("says when the list cannot be read, and keeps what it had", async () => {
    served = () => ({ ok: false, status: 500, body: null });
    await act(async () => root.render(<RunnerErrorsSettings onLog={log} />));
    await settle();
    expect(text()).toContain("could not be read: the runner answered HTTP 500");
    expect(text()).not.toContain("Nothing here needs you");
    await show(answer({ entries: [entry("a")] }));
    await click("Refresh");
    expect(text()).toContain("text of a");
    served = () => ({ ok: false, status: 500, body: null });
    await click("Refresh");
    expect(text()).toContain("Below is what was read last.");
    expect(text()).toContain("text of a");
  });

  it("asks for a look and shows the answer on that row", async () => {
    await show(answer({ entries: [heldBack("a")] }));
    await click("reported on the third (1)");
    reported = { finding_id: "f", session: null, not_starting: null };
    await click("Have it looked at");
    expect(fetched).toHaveBeenCalledWith(`http://runner/runner-errors/${"a".repeat(16)}/report`, {
      method: "POST",
    });
    expect(text()).toContain("Reported. A session can start any minute.");
    // from now on the row says it, and what was said then is over
    served = () => ({
      ok: true,
      status: 200,
      body: answer({ entries: [entry("a", { state: "answered" })] }),
    });
    await click("Refresh");
    expect(text()).not.toContain("Reported. A session");
  });

  it("does not take a refusal for a report", async () => {
    await show(answer({ entries: [heldBack("a")] }));
    await click("reported on the third (1)");
    reported = { error: "origin not allowed" };
    await click("Have it looked at");
    expect(text()).toContain("Not reported:");
    expect(text()).not.toContain("any minute");
  });

  it("a slow answer does not replace a later one", async () => {
    await show(answer({ entries: [entry("a")] }));
    let finish: (response: unknown) => void = () => {};
    fetched.mockReturnValueOnce(new Promise((done) => (finish = done)));
    await click("Refresh");
    served = () => ({ ok: true, status: 200, body: answer({ entries: [entry("b")] }) });
    await click("Refresh");
    const old = answer({ entries: [entry("a")] });
    await act(async () => finish({ ok: true, status: 200, json: async () => old }));
    expect(text()).toContain("text of b");
  });

  it("opens the group its error is in", async () => {
    showRunnerError("a".repeat(16));
    await show(answer({ entries: [heldBack("a"), entry("b", { state: "relayed" })] }));
    expect(text()).toContain("second line of a");
    expect(text()).not.toContain("passes on the failure");
    await click("reported on the third (1)");
    expect(text()).not.toContain("text of a");
  });

  it("closes a group of results it was opened at", async () => {
    showRunnerError("a".repeat(16));
    await show(answer({ entries: [entry("a", { state: "fixed_later" })] }));
    expect(text()).toContain("text of a");
    await click("1 landed and comes with the next update");
    expect(text()).not.toContain("text of a");
  });

  it("opens at the error it was called for", async () => {
    showRunnerError("b".repeat(16));
    await show(answer({ entries: [entry("a"), entry("b")] }));
    expect(text()).toContain("second line of b");
    expect(text()).not.toContain("second line of a");
    await act(async () => showRunnerError("a".repeat(16)));
    expect(text()).toContain("second line of a");
  });

  it("opens a public issue only after its text was shown, and notes it", async () => {
    await show(external({ entries: [entry("c")] }));
    await click("Report it");
    expect(openUrl).not.toHaveBeenCalled();
    expect(text()).toContain("GitHub issues are public.");
    await click("Report on GitHub");
    const form = new URL(openUrl.mock.calls[0][0]).searchParams;
    expect(form.get("body")).toContain("c".repeat(16));
    expect(`${form.get("title")} ${form.get("body")}`).not.toContain("text of c");
    expect(fetched).toHaveBeenCalledWith(
      `http://runner/runner-errors/${"c".repeat(16)}/issue-opened`,
      { method: "POST" },
    );
  });

  it("the button of an open row leads to its report, and later to the public ones", async () => {
    await show(external({ entries: [entry("c")] }));
    await click("text of c");
    await click("Report it");
    expect(document.activeElement?.textContent).toBe("Report on GitHub");
    await show(external({ entries: [entry("c", { issue_opened_at: ago(0) })] }));
    await click("Refresh");
    await click("See your report");
    expect(openUrl.mock.lastCall?.[0]).toContain(`issues?q=%22${"c".repeat(16)}`);
  });

  /** Answers `/health` with a Telemetry switch that is on or off. */
  const telemetry = (allowed: boolean, source = "default") => {
    const others = fetched.getMockImplementation()!;
    const flow = {
      allowed,
      source,
      decided_by: "default",
      refused: 0,
      applies_at_next_start: false,
    };
    fetched.mockImplementation(async (url: string, init?: { method: string }) =>
      url.endsWith("/health")
        ? { ok: true, json: async () => ({ data: { egress: { telemetry: flow } } }) }
        : others(url, init),
    );
  };
  const command = (name: string, result: unknown) => {
    const others = invoke.getMockImplementation()!;
    invoke.mockImplementation(async (asked: string) => (asked === name ? result : others(asked)));
  };
  /** The pages that were asked for while `steps` ran. */
  const tabs = async (steps: () => PromiseLike<void>) => {
    const seen: string[] = [];
    const hear = (event: Event) => seen.push((event as CustomEvent<{ tab: string }>).detail.tab);
    window.addEventListener("ui-bridge-set-tab", hear);
    await steps();
    window.removeEventListener("ui-bridge-set-tab", hear);
    return seen;
  };

  it("says what Telemetry sends only when it was read", async () => {
    await show(external());
    expect(text()).toContain("Whether Telemetry is on could not be read");
    for (const allowed of [true, false]) {
      await act(async () => root.render(null));
      telemetry(allowed);
      await show(external());
      expect(text()).toContain(allowed ? "Telemetry is on:" : "Telemetry is off:");
    }
  });

  it("does not take a Telemetry switch nobody has answered for one that is off", async () => {
    telemetry(false, "unknown");
    await show(external());
    expect(text()).toContain("Whether Telemetry is on could not be read");
    telemetry(true);
    await click("Refresh");
    expect(text()).toContain("Telemetry is on:");
  });

  it("speaks of a newer version only when there is one", async () => {
    await show(external());
    expect(text()).not.toContain("is out");
    const answers: [unknown, string][] = [
      [{ success: true, data: { available: true, version: "1.0.14" } }, "Version 1.0.14 is out;"],
      [{ success: false }, "It could not be checked whether a newer version is out"],
      [{ success: false, data: { available: true, version: "9" } }, "It could not be checked"],
    ];
    for (const [result, sentence] of answers) {
      await act(async () => root.render(null));
      command("check_for_updates", result);
      await show(external());
      expect(text()).toContain(sentence);
      expect(text().includes("Version ")).toBe(sentence.startsWith("Version"));
    }
  });

  it("each next step leads to its page", async () => {
    const met = (sig: string, facts: RunnerError["facts"]) => entry(sig, { facts });
    await show(
      external({
        critical_disks: ["/data", "/"],
        entries: [
          met("a", { failures: ["no_space_left"] }),
          met("b", { failures: ["timed_out"] }),
          met("c", { exit: 1 }),
        ],
      }),
    );
    const seen = await tabs(async () => {
      await click("Free disk space on /data, /");
      await click("Check the connection");
      await click("See its output in the Process Manager");
    });
    expect(seen).toEqual(["settings-storage", "settings-backend-connection", "processes"]);
  });

  it("parts what happened before the start of the runner", async () => {
    const line = "Below: before that.";
    const old = entry("b", { seen: { ...entry("b").seen, last_seen: ago(DAY) } });
    await show(external({ entries: [entry("a")] }));
    expect(text()).not.toContain(line);
    await show(external({ entries: [old, entry("a")] }));
    await click("Refresh");
    expect(text().indexOf("text of a")).toBeLessThan(text().indexOf(line));
    expect(text().indexOf(line)).toBeLessThan(text().indexOf("text of b"));
    await show(external({ started_at: null, entries: [old, entry("a")] }));
    await click("Refresh");
    expect(text()).not.toContain(line);
  });

  it("says that a server's fault is recorded, and of no other error", async () => {
    await show(external({ entries: [entry("a", { state: "own_check" }), entry("b")] }));
    await click("Qontinui's server had a fault");
    expect(text()).toContain("Also recorded as a finding in your organisation.");
    await click("text of b");
    expect(text()).not.toContain("Also recorded as a finding");
  });

  it("leads to the Error Monitor, or to a first log source", async () => {
    await show(external());
    expect(await tabs(() => click("Add a log source"))).toEqual(["settings-log-sources"]);
    await act(async () => root.render(null));
    command("get_global_log_sources", { data: { sources: [{ enabled: true }] } });
    await show(external());
    expect(await tabs(() => click("Open the Error Monitor"))).toEqual(["error-monitor"]);
  });

  it("opens at the error it was called for in this view too", async () => {
    showRunnerError("b".repeat(16));
    await show(external({ entries: [entry("a"), entry("b", { state: "relayed" })] }));
    expect(text()).toContain("second line of b");
    expect(text()).not.toContain("second line of a");
  });

  it("a wide window shows the first error beside the list", async () => {
    const query = { matches: true, addEventListener: vi.fn(), removeEventListener: vi.fn() };
    vi.stubGlobal("matchMedia", () => query);
    try {
      await show(external({ entries: [entry("a"), entry("b")] }));
      expect(text()).toContain("second line of a");
      expect(text()).not.toContain("second line of b");
      await click("text of b");
      expect(text()).toContain("second line of b");
      expect(text()).not.toContain("second line of a");
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it("says that it reads until it has read", async () => {
    fetched.mockImplementation(() => new Promise(() => {}));
    await act(async () => root.render(<RunnerErrorsSettings onLog={log} />));
    expect(text()).toContain("Reading the list…");
    await act(async () => root.render(null));
    fetched.mockImplementation(async () => ({ ok: false, status: 500, json: async () => null }));
    await act(async () => root.render(<RunnerErrorsSettings onLog={log} />));
    await settle();
    expect(text()).not.toContain("Reading the list…");
  });

  it("leads an operator to what it speaks of", async () => {
    const mine = entry("a", { state: "reported", reported_at: ago(DAY / 24) });
    const coord = answer().coord!;
    const errors = [{ sig: mine.sig, open: true, on_list: true, left_over: false }];
    const running = {
      state: "running",
      since: ago(60_000),
      gate_id: "g-1",
      computer: "nawa",
      waits_for: null,
    };
    const status = { ...coord.status, session: running, errors } as typeof coord.status;
    const off = { hold: "telemetry_off", detail: null, clean_build: true };
    await show(answer({ coord: { ...coord, status }, sending: off, entries: [mine] }));
    expect(() => button("Sign in")).toThrow();
    const links = async (name: string) => {
      for (const link of host.querySelectorAll<HTMLElement>("button, a")) {
        if (link.textContent === name) await act(async () => link.click());
      }
      return openUrl.mock.lastCall?.[0];
    };
    expect(await links("Show it")).toBe("https://web/admin/coord/gates?gate=g-1");
    expect(await links("Telemetry switch")).toBe(
      "https://web/admin/coord/tenant-policy#egress-telemetry",
    );
    expect(await links("Spawns page")).toBe("https://web/admin/coord/spawns");

    const out = { hold: "signed_out", detail: null, clean_build: true };
    await show(answer({ sending: out }));
    await click("Refresh");
    expect(await tabs(() => click("Sign in"))).toEqual(["settings-account"]);
  });
});
