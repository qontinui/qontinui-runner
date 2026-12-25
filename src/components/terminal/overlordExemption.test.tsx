// @vitest-environment jsdom
/**
 * The "Hands off" button (`overlordExemption.ts`, `OverlordExemptionButton.tsx`;
 * plan `2026-12-25-per-session-overlord-exemption-and-device-wake-budget`):
 * what each state shows, what a press sends, and that nothing it shows is
 * ahead of the runner.
 */

import { readFileSync } from "node:fs";
import { join } from "node:path";

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { SessionOrg, SessionOrgApplyResponse, SessionOrgOp } from "./sessionOrgTypes";
import type { SessionOrgView } from "./useSessionOrg";

const h = vi.hoisted(() => ({
  view: { phase: "loading" } as unknown,
  apply: undefined as unknown,
  gesture: "person" as "person" | "script" | "none",
}));
vi.mock("./useSessionOrg", () => ({
  useSessionOrg: () => ({ view: h.view, apply: h.apply }),
}));

vi.mock("./gestureTrust", () => ({ lastGesture: () => h.gesture }));

import { exemptionState, exemptionText } from "./overlordExemption";
import {
  OverlordExemptionButton,
  OverlordExemptionMarker,
  OverlordExemptionMenuItem,
} from "./OverlordExemptionButton";
import { SessionOrgStartOver } from "./SessionOrgStartOver";
import { applyOpsOptimistic } from "./sessionOrgOptimistic";

let nextId = 0;
/** Saves are kept per session for the webview's life, so each test has its own. */
let SID = "";

const known = (exemption?: object): SessionOrgView => ({
  phase: "known",
  org: {
    members: exemption ? { [SID]: { overlordExemption: exemption } } : {},
  } as unknown as SessionOrg,
  pending: 0,
  lastError: null,
});
const byPerson = (exempt: boolean) => ({ exempt, setAt: 1_700_000_000_000, by: "person" });
const bySession = (exempt: boolean) => ({
  ...byPerson(exempt),
  by: "session",
  bySession: "s9",
  reason: "the user asked",
});

const press = (button: HTMLElement) => act(() => button.click());

let container: HTMLDivElement;
let root: Root;

function render(claudeSessionId: string | undefined = SID): HTMLButtonElement | null {
  act(() => {
    root.render(<OverlordExemptionButton claudeSessionId={claudeSessionId} />);
  });
  return container.querySelector("button");
}

beforeEach(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  SID = `sid-${nextId++}`;
  h.gesture = "person";
  container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
});

afterEach(() => {
  act(() => root.unmount());
  container.remove();
});

describe("what the button shows", () => {
  it("is a quiet, unpressed toggle by default", () => {
    h.view = known();
    const b = render()!;
    expect(b.dataset.exemptionState).toBe("off");
    expect(b.getAttribute("aria-pressed")).toBe("false");
    expect(b.textContent).toBe("Automatic");
    expect(b.title).toContain("The fleet looks after this session");
  });

  it("is a lit chip while the session is exempt", () => {
    h.view = known(byPerson(true));
    const b = render()!;
    expect(b.dataset.exemptionState).toBe("exempt");
    expect(b.getAttribute("aria-pressed")).toBe("true");
    expect(b.textContent).toBe("Hands off until you press");
    expect(b.title).toMatch(/^Hands off since /);
    expect(b.querySelector("[data-exemption-by-session]")).toBeNull();
  });

  it.each([
    [{ phase: "loading" }, "not read yet"],
    [{ phase: "unknown", reason: "torn file", preservedAt: null }, "torn file"],
  ])("is a disabled `?` while the store cannot be read (%o)", (view, reason) => {
    h.view = view;
    const b = render()!;
    expect(b.dataset.exemptionState).toBe("unreadable");
    expect(b.hasAttribute("aria-pressed")).toBe(false);
    expect(b.getAttribute("aria-disabled")).toBe("true");
    expect(b.textContent).toBe("?");
    expect(b.title).toContain(reason);
  });

  it.each([true, false])("says who, when a session set it (%s)", (exempt) => {
    h.view = known(bySession(exempt));
    const b = render()!;
    expect(b.querySelector("[data-exemption-by-session]")).not.toBeNull();
    expect(b.title).toContain("session s9: the user asked");
  });

  // Below the collapse width only the words may go: the icon is the state.
  it.each([false, true])("keeps its icon at every width (exempt: %s)", (exempt) => {
    h.view = known(exempt ? byPerson(true) : undefined);
    const b = render()!;
    expect(b.className).toContain("min-w-[18px]");
    expect(b.className).not.toContain("hidden @");
    expect(b.className).not.toContain("/zone:hidden");
    const icon = b.querySelector("svg")!;
    expect(icon.getAttribute("class")).toContain("shrink-0");
    expect(icon.getAttribute("class")).not.toContain("/zone:hidden");
    expect(b.querySelector("span")!.className).toContain("/zone:hidden");
  });

  it.each([
    [undefined, "off", ""],
    [byPerson(true), "exempt", "Hands off"],
  ])("the Session Manager row shows the same state (%o)", (record, kind, words) => {
    h.view = known(record);
    act(() => root.render(<OverlordExemptionMarker claudeSessionId={SID} />));
    const marker = container.querySelector<HTMLElement>(
      `[data-testid="session-exemption-${SID}"]`,
    )!;
    expect(marker.dataset.exemptionState).toBe(kind);
    expect(marker.textContent).toBe(words);
  });

  it("is not there without a Claude session", () => {
    h.view = known();
    for (const none of ["", " "]) expect(render(none)).toBeNull();
    act(() => root.render(<OverlordExemptionButton claudeSessionId={undefined} />));
    expect(container.querySelector("button")).toBeNull();
  });
});

describe("a press", () => {
  function deferredApply() {
    const sent: SessionOrgOp[][] = [];
    let answer!: (r: SessionOrgApplyResponse) => void;
    let fail!: (e: Error) => void;
    h.apply = (ops: SessionOrgOp[]) => {
      sent.push(ops);
      return new Promise<SessionOrgApplyResponse>((res, rej) => {
        answer = res;
        fail = rej;
      });
    };
    const result = (ok: boolean, error: string | null) =>
      ({ results: [{ ok, error, groupId: null }] }) as unknown as SessionOrgApplyResponse;
    return {
      sent,
      ok: () => act(async () => answer(result(true, null))),
      refuse: (code: string) => act(async () => answer(result(false, code))),
      fail: (m: string) => act(async () => fail(new Error(m))),
    };
  }

  it("keeps the old state, dimmed, until the runner answers, and sends one op", async () => {
    h.view = known();
    const door = deferredApply();
    const b = render()!;
    act(() => b.click());
    act(() => b.click());
    expect(door.sent).toEqual([[{ op: "setOverlordExempt", claudeSessionId: SID, exempt: true }]]);
    expect(b.dataset.exemptionState).toBe("off");
    expect(b.title).toBe("Saving");
    expect(b.getAttribute("aria-disabled")).toBe("true");
    await door.ok();
    expect(b.getAttribute("aria-disabled")).toBe("false");
  });

  it("turns an exempt session's off", () => {
    h.view = known(byPerson(true));
    const door = deferredApply();
    press(render()!);
    expect(door.sent[0][0]).toMatchObject({ exempt: false });
  });

  it("a click a script made is not recorded as a person's", () => {
    h.view = known();
    const door = deferredApply();
    h.gesture = "script";
    press(render()!);
    expect(door.sent[0][0]).toMatchObject({
      bySession: "unknown",
      reason: "pressed by a script, not by a person",
    });
  });

  it("a refusal and a failure stay on the control, on the old state", async () => {
    h.view = known();
    const door = deferredApply();
    const b = render()!;
    act(() => b.click());
    await door.refuse("exemption_needs_reason");
    expect(b.title).toContain("Not saved: exemption_needs_reason.");
    expect(b.dataset.exemptionState).toBe("off");
    act(() => b.click());
    await door.fail("disk full");
    expect(b.title).toContain("Not saved: disk full.");
  });

  it("the menu entry sends the same op and does nothing while unreadable", () => {
    const item = () => {
      act(() => {
        root.render(
          <OverlordExemptionMenuItem claudeSessionId={SID} className="" close={() => {}} />,
        );
      });
      return container.querySelector("button")!;
    };
    const door = deferredApply();
    h.view = { phase: "unknown", reason: "torn", preservedAt: null };
    press(item());
    expect(door.sent).toEqual([]);
    h.view = known();
    press(item());
    expect(door.sent[0][0]).toMatchObject({ claudeSessionId: SID, exempt: true });
  });
});

describe("the optimistic org", () => {
  const org = {
    members: {},
    groups: [],
    recentlyClosed: [],
    savedViews: [],
    dismissedSuggestions: [],
  } as unknown as SessionOrg;

  it("never previews the exemption", () => {
    const op = { op: "setOverlordExempt", claudeSessionId: "s", exempt: true } as const;
    expect(applyOpsOptimistic(org, [op])).toEqual(org);
  });

  it("keeps an exempt member that holds nothing else", () => {
    const member = {
      groupId: null,
      order: 0,
      pinned: false,
      tags: [],
      muted: true,
      snoozedUntil: null,
      lastSeenAt: null,
      overlordExemption: byPerson(true),
    };
    const held = { ...org, members: { s: member } } as unknown as SessionOrg;
    const next = applyOpsOptimistic(held, [{ op: "setMuted", sessionKeys: ["s"], muted: false }]);
    expect(next.members.s.overlordExemption).toEqual(byPerson(true));
  });
});

it("the state follows the session id and is never off while unknown", () => {
  const view = known(byPerson(true));
  expect(exemptionState(view, ` ${SID} `).kind).toBe("exempt");
  expect(exemptionState(view, "other")).toEqual({ kind: "off", changedBy: null });
  const unknown: SessionOrgView = { phase: "unknown", reason: "x", preservedAt: null };
  expect(exemptionText(exemptionState(unknown, SID))).toContain(
    "types nothing in and closes nothing",
  );
});

// Two of the four headers need a live pane to render, so their mounts are pinned
// by source: on every local tab, on no remote one, and never hidden.
it.each(["ZoneLabel", "CompactZoneCard", "MaximizedHeader", "ZoneCell"])(
  "%s mounts the button for a local tab only",
  (header) => {
    const src = readFileSync(join(__dirname, "zone-grid", `${header}.tsx`), "utf8");
    expect(src.match(/<OverlordExemptionButton/g)).toHaveLength(1);
    expect(src).toContain(
      "{!tab.remote && <OverlordExemptionButton claudeSessionId={tab.claudeSessionId} />}",
    );
  },
);

describe("Start over", () => {
  const unreadable: SessionOrgView = { phase: "unknown", reason: "torn", preservedAt: "C:/f.json" };
  const show = (view: SessionOrgView, apply: unknown) => {
    h.view = view;
    h.apply = apply;
    act(() => root.render(<SessionOrgStartOver key={view.phase} />));
  };
  const button = (name: string) =>
    container.querySelector<HTMLButtonElement>(
      `[data-ui-bridge-id="terminal.session-org.${name}"]`,
    );

  it("asks first, names what is lost, and acknowledges it", async () => {
    const apply = vi.fn().mockResolvedValue({ results: [{ ok: false, error: "preserve_failed" }] });
    show(unreadable, apply);
    press(button("start-over")!);
    expect(apply).not.toHaveBeenCalled();
    expect(container.textContent).toContain('every "Hands off", is lost');
    await act(async () => button("start-over-confirm")!.click());
    expect(apply).toHaveBeenCalledWith([
      { op: "resetAfterUnknown", acknowledgeExemptionLoss: true },
    ]);
    expect(container.textContent).toContain("Not done: preserve_failed");
  });

  it("is offered only for a file that cannot be read", () => {
    for (const view of [
      known(),
      { phase: "loading" } as const,
      { phase: "unknown", reason: "runner gone", preservedAt: null } as const,
    ]) {
      show(view, vi.fn());
      expect(button("start-over")).toBeNull();
    }
  });
});
