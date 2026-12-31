/**
 * Tests for the pure page-reconciliation helper `reconcilePages` — the logic
 * that unions persisted page tabs with the distinct backend page_ids (from
 * `terminal_list` live terminals AND `terminal_session_list_open` durable
 * restore records) so a backend-spawned continuation on a freshly-minted
 * page_id gets a visible, selectable tab.
 *
 * vitest runs `environment: "node"` with no React Testing Library, so we
 * exercise the exported pure helper directly (same precedent as
 * `fetchOpenRecords` in `useTerminalInitialization.test.ts`). The component
 * effect just feeds this helper the unioned id set, so testing the helper
 * covers the reconciliation behavior without booting React or Tauri.
 */

import { describe, it, expect, beforeEach } from "vitest";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";

import { instanceStorage } from "@/lib/instance-storage";
import { setPageBindings } from "@/lib/pageBindings";
import { resolveSpawnWorkingDir } from "./useTerminalManager";
import {
  reconcilePages,
  isSpawnGroupPageId,
  reorderPagesArray,
  keyboardReorderTarget,
  computeVisiblePages,
  emptyPageIds,
  pageIdsFromTerminals,
  pageIdsFromSessions,
  applyPageDefaultWorkingDir,
  resolveProjectPage,
  loadPages,
  PAGES_STORAGE_KEY,
  useTerminalPages,
  type TerminalPageConfig,
} from "./useTerminalPages";

const DEFAULT: TerminalPageConfig = { id: "default", name: "Terminal", createdAt: 0 };

describe("pageIdsFromTerminals (wire-field contract)", () => {
  it("reads the camelCase `pageId` field TerminalInfo actually serializes", () => {
    // Regression guard: TerminalInfo is #[serde(rename_all = "camelCase")], so
    // the live wire field is `pageId`. Reading `page_id` here silently lands
    // every terminal on "default" — the bug caught by temp-runner verification.
    expect(pageIdsFromTerminals([{ pageId: "minted-1" }, { pageId: "minted-2" }])).toEqual([
      "minted-1",
      "minted-2",
    ]);
  });

  it("falls back to legacy snake_case `page_id` and to 'default' when absent", () => {
    expect(pageIdsFromTerminals([{ page_id: "legacy" }])).toEqual(["legacy"]);
    expect(pageIdsFromTerminals([{}])).toEqual(["default"]);
    expect(pageIdsFromTerminals([{ pageId: "" }])).toEqual(["default"]);
  });
});

describe("pageIdsFromSessions (wire-field contract)", () => {
  it("reads the camelCase `pageId` field on durable restore records", () => {
    expect(pageIdsFromSessions([{ pageId: "cold-1" }, {}])).toEqual(["cold-1", "default"]);
  });
});

describe("reconcilePages", () => {
  it("titles a typed spawn page by its id and numbers only the minted ones", () => {
    const out = reconcilePages([DEFAULT], ["post-merge-1", "minted-x", "stewards-2"]);
    expect(out.map((p) => p.name)).toEqual(["Terminal", "post-merge-1", "Page 1", "stewards-2"]);
  });

  it("a typed page never takes a name an operator page already carries", () => {
    const taken = { id: "op-1", name: "impl-1", createdAt: 1, origin: "operator" as const };
    const out = reconcilePages([DEFAULT, taken], ["impl-1"]);
    expect(out.map((p) => p.name)).toEqual(["Terminal", "impl-1", "impl-1 2"]);
    expect(out[2]).toMatchObject({ id: "impl-1", origin: "auto" });
  });

  it("appends a synthesized tab for a backend id absent from persisted (terminal_list source)", () => {
    // terminal_list yields a live terminal's page_id not in the tab list.
    const out = reconcilePages([DEFAULT], ["default", "minted-1"]);
    expect(out.map((p) => p.id)).toEqual(["default", "minted-1"]);
    const synth = out.find((p) => p.id === "minted-1")!;
    expect(synth.name).toBe("Page 1");
    expect(synth.createdAt).toBeGreaterThan(0);
  });

  it("reconstructs the tab from the durable restore source with terminal_list empty (cold restart)", () => {
    // On a cold restart terminal_list is empty; the only signal is the durable
    // pageId from terminal_session_list_open. The unioned set still contains it.
    const out = reconcilePages([DEFAULT], ["minted-cold"]);
    expect(out.map((p) => p.id)).toEqual(["default", "minted-cold"]);
    expect(out.find((p) => p.id === "minted-cold")!.name).toBe("Page 1");
  });

  it("preserves operator pages + names and never duplicates 'default'", () => {
    const persisted: TerminalPageConfig[] = [
      DEFAULT,
      { id: "op-a", name: "My Work", createdAt: 100 },
      { id: "op-b", name: "Logs", createdAt: 200 },
    ];
    // Backend reports default again plus a new minted id.
    const out = reconcilePages(persisted, ["default", "op-a", "minted-x"]);
    // Existing pages + names untouched, default not duplicated, "default" never synthesized.
    expect(out.slice(0, 3)).toEqual(persisted);
    expect(out.filter((p) => p.id === "default")).toHaveLength(1);
    const synth = out.find((p) => p.id === "minted-x")!;
    // No existing "Page N" → the next auto name is "Page 1" (never a count).
    expect(synth.name).toBe("Page 1");
    expect(synth.origin).toBe("auto");
  });

  it("returns the SAME array reference when every backend id is already persisted", () => {
    const persisted: TerminalPageConfig[] = [
      DEFAULT,
      { id: "op-a", name: "My Work", createdAt: 100 },
    ];
    const out = reconcilePages(persisted, ["default", "op-a"]);
    expect(out).toBe(persisted);
  });

  it("does not duplicate 'default' when it is already persisted (both backend sources report it)", () => {
    const persisted = [DEFAULT];
    const out = reconcilePages(persisted, ["default", "default"]);
    // Already known → nothing missing → same reference returned, single default tab.
    expect(out).toBe(persisted);
    expect(out.map((p) => p.id)).toEqual(["default"]);
  });

  it("synthesizes a 'Terminal' tab for 'default' when the operator layout dropped it but the backend still parks terminals there", () => {
    // The orphaning bug: once the operator has created pages, `loadPages` no
    // longer injects the default page, so it is ABSENT from `persisted`. A
    // terminal created via `POST /terminals` with pageId "default" lands there
    // and must still get a visible, selectable tab (regression for the
    // 2026-07-18 fan-out, where API-spawned terminals vanished onto "default").
    const persisted: TerminalPageConfig[] = [
      { id: "op-a", name: "My Work", createdAt: 100 },
      { id: "op-b", name: "Logs", createdAt: 200 },
    ];
    const out = reconcilePages(persisted, ["default", "op-a"]);
    expect(out.map((p) => p.id)).toEqual(["op-a", "op-b", "default"]);
    // "default" keeps its canonical name, not a sequential "Page N".
    expect(out.find((p) => p.id === "default")!.name).toBe("Terminal");
  });

  it("normalizes an empty/falsy backend id to 'default' (no spurious tab)", () => {
    const out = reconcilePages([DEFAULT], [""]);
    expect(out.map((p) => p.id)).toEqual(["default"]);
  });

  it("dedupes the same minted id appearing in both backend sources into one tab", () => {
    // Simulates the unioned set already collapsing duplicates, plus a guard
    // against the same id arriving twice in the iterable.
    const out = reconcilePages([DEFAULT], ["minted-dup", "minted-dup"]);
    expect(out.map((p) => p.id)).toEqual(["default", "minted-dup"]);
  });

  it("numbers multiple new pages sequentially", () => {
    const out = reconcilePages([DEFAULT], ["a", "b"]);
    const names = out.filter((p) => p.id !== "default").map((p) => p.name);
    expect(names).toEqual(["Page 1", "Page 2"]);
  });
});

describe("reorderPagesArray (drag-to-reorder)", () => {
  const A: TerminalPageConfig = { id: "a", name: "A", createdAt: 1 };
  const B: TerminalPageConfig = { id: "b", name: "B", createdAt: 2 };
  const C: TerminalPageConfig = { id: "c", name: "C", createdAt: 3 };

  it("moves a page forward to sit immediately before the target", () => {
    const out = reorderPagesArray([A, B, C], "a", "c");
    expect(out.map((p) => p.id)).toEqual(["b", "a", "c"]);
  });

  it("moves a page backward to sit immediately before the target", () => {
    const out = reorderPagesArray([A, B, C], "c", "a");
    expect(out.map((p) => p.id)).toEqual(["c", "a", "b"]);
  });

  it("is a no-op (same reference) when source and target are the same id", () => {
    const pages = [A, B, C];
    expect(reorderPagesArray(pages, "b", "b")).toBe(pages);
  });

  it("is a no-op (same reference) when the source id is unknown", () => {
    const pages = [A, B, C];
    expect(reorderPagesArray(pages, "missing", "a")).toBe(pages);
  });

  it("is a no-op (same reference) when the target id is unknown", () => {
    const pages = [A, B, C];
    expect(reorderPagesArray(pages, "a", "missing")).toBe(pages);
  });

  it("does not mutate the input array", () => {
    const pages = [A, B, C];
    const snapshot = [...pages];
    reorderPagesArray(pages, "a", "c");
    expect(pages).toEqual(snapshot);
  });

  it("preserves every page's own fields (only order changes)", () => {
    const out = reorderPagesArray([A, B, C], "c", "a");
    expect(out.find((p) => p.id === "c")).toEqual(C);
  });

  it("moves a page to the end when targetId is null", () => {
    const out = reorderPagesArray([A, B, C], "a", null);
    expect(out.map((p) => p.id)).toEqual(["b", "c", "a"]);
  });

  it("is a no-op (same reference) when the last page is dropped past itself (null target)", () => {
    const pages = [A, B, C];
    expect(reorderPagesArray(pages, "c", null)).toBe(pages);
  });

  it("is a no-op (same reference) when a drop would not change the order", () => {
    // "a" is already immediately before "b" — dropping it there again must
    // not allocate a new (element-wise identical) array.
    const pages = [A, B, C];
    expect(reorderPagesArray(pages, "a", "b")).toBe(pages);
  });
});

describe("keyboardReorderTarget (Alt+Arrow index math)", () => {
  // Deliberately 4 pages: the "moving right" arithmetic (target = 2 slots
  // ahead, or end) only distinguishes itself from a naive "1 slot ahead"
  // once there's a 4th page to expose the off-by-one.
  const P = ["a", "b", "c", "d"].map((id, i) => ({ id, name: id, createdAt: i }));

  it("left: targets the immediate predecessor, producing a one-slot move", () => {
    // Moving "b" (index 1) left of "a" is exactly what reorderPagesArray
    // does when told to insert "b" before "a".
    expect(keyboardReorderTarget(P, "b", "left")).toBe("a");
    const out = reorderPagesArray(P, "b", keyboardReorderTarget(P, "b", "left")!);
    expect(out.map((p) => p.id)).toEqual(["b", "a", "c", "d"]);
  });

  it("left: no-op (undefined) at the first tab", () => {
    expect(keyboardReorderTarget(P, "a", "left")).toBeUndefined();
  });

  it("right: targets two slots ahead, producing a one-slot move (not a two-slot jump)", () => {
    // "b" (index 1) moving right should land just past "c" — a plain swap
    // with "c" — which means the reorderPagesArray TARGET is "d" (index 3).
    expect(keyboardReorderTarget(P, "b", "right")).toBe("d");
    const out = reorderPagesArray(P, "b", keyboardReorderTarget(P, "b", "right")!);
    expect(out.map((p) => p.id)).toEqual(["a", "c", "b", "d"]);
  });

  it("right: targets null (append-at-end) at the second-to-last tab", () => {
    // "c" (index 2, second-to-last of 4) has nothing two slots ahead.
    expect(keyboardReorderTarget(P, "c", "right")).toBeNull();
    const out = reorderPagesArray(P, "c", keyboardReorderTarget(P, "c", "right")!);
    expect(out.map((p) => p.id)).toEqual(["a", "b", "d", "c"]);
  });

  it("right: no-op (undefined) at the last tab", () => {
    expect(keyboardReorderTarget(P, "d", "right")).toBeUndefined();
  });

  it("no-op (undefined) for an unknown page id, either direction", () => {
    expect(keyboardReorderTarget(P, "missing", "left")).toBeUndefined();
    expect(keyboardReorderTarget(P, "missing", "right")).toBeUndefined();
  });
});

describe("computeVisiblePages (default-tab visibility)", () => {
  const OP_A: TerminalPageConfig = { id: "op-a", name: "My Work", createdAt: 100 };
  const OP_B: TerminalPageConfig = { id: "op-b", name: "Logs", createdAt: 200 };

  it("hides the empty 'default' page from the tab strip when other pages exist", () => {
    // The P6 boot bug: default persisted but holds no live/restorable session.
    const out = computeVisiblePages([OP_A, DEFAULT], new Set());
    expect(out.map((p) => p.id)).toEqual(["op-a"]);
  });

  it("shows the 'default' page as soon as it hosts ≥1 session (681e1112f home preserved)", () => {
    // An API-created terminal (POST /terminals, no pageId) lands on "default";
    // reconcile puts "default" in occupiedPageIds → the tab must reappear.
    const out = computeVisiblePages([OP_A, DEFAULT], new Set(["default"]));
    expect(out.map((p) => p.id)).toEqual(["op-a", "default"]);
  });

  it("always shows a USER page even when it hosts zero sessions", () => {
    // Only "default" is special-cased; an operator-created empty page still
    // renders its tab (they made it on purpose — predictability).
    const out = computeVisiblePages([OP_A, OP_B, DEFAULT], new Set(["op-a"]));
    // op-a occupied, op-b empty (still shown), default empty (hidden).
    expect(out.map((p) => p.id)).toEqual(["op-a", "op-b"]);
  });

  it("shows a solo empty 'default' rather than rendering an empty tab strip (first boot)", () => {
    // Never leave the active page without a visible tab: if hiding the empty
    // default would leave nothing, show it anyway.
    const out = computeVisiblePages([DEFAULT], new Set());
    expect(out.map((p) => p.id)).toEqual(["default"]);
  });

  it("keeps an active 'default' visible until occupancy is known", () => {
    const ids = (activeUntilKnown: string | null) =>
      computeVisiblePages([OP_A, DEFAULT], new Set(), activeUntilKnown).map((p) => p.id);
    expect(ids("default")).toEqual(["op-a", "default"]);
    expect(ids("op-a")).toEqual(["op-a"]);
    expect(ids(null)).toEqual(["op-a"]);
  });

  it("active-page fallback: hiding an active empty default leaves a visible page to activate", () => {
    // The hook's normalize-active effect activates visiblePages[0] when the
    // active id has no visible tab. With default active+hidden, the first
    // visible page is a real, selectable tab — never the hidden default.
    const visible = computeVisiblePages([DEFAULT, OP_A], new Set(["op-a"]));
    expect(visible.map((p) => p.id)).toEqual(["op-a"]);
    expect(visible.some((p) => p.id === "default")).toBe(false);
    expect(visible.length).toBeGreaterThan(0);
    expect(visible[0].id).toBe("op-a");
  });

  it("returns the input array (same order) untouched when nothing needs hiding", () => {
    const pages = [OP_A, DEFAULT];
    const out = computeVisiblePages(pages, new Set(["op-a", "default"]));
    expect(out.map((p) => p.id)).toEqual(["op-a", "default"]);
  });
});

// ---------------------------------------------------------------------------
// Projects dashboard §7.2 — `defaultWorkingDir` + dangling-page-id tolerance.
// ---------------------------------------------------------------------------

describe("applyPageDefaultWorkingDir", () => {
  const PAGES: TerminalPageConfig[] = [DEFAULT, { id: "op-a", name: "My Work", createdAt: 100 }];
  const ROOT = "D:\\projects\\pizzeria";

  it("sets the page default and leaves every other page untouched", () => {
    const out = applyPageDefaultWorkingDir(PAGES, "op-a", ROOT);
    expect(out).not.toBe(PAGES);
    expect(out.find((p) => p.id === "op-a")!.defaultWorkingDir).toBe(ROOT);
    expect(out.find((p) => p.id === "default")).toBe(DEFAULT);
  });

  it("trims, and treats a blank value as CLEARING the field", () => {
    expect(applyPageDefaultWorkingDir(PAGES, "op-a", `  ${ROOT}  `)[1].defaultWorkingDir).toBe(
      ROOT,
    );
    const set = applyPageDefaultWorkingDir(PAGES, "op-a", ROOT);
    const cleared = applyPageDefaultWorkingDir(set, "op-a", "   ");
    // Cleared DELETES the key, so a cleared page serializes byte-identically
    // to one that never carried the field.
    expect("defaultWorkingDir" in cleared[1]).toBe(false);
  });

  it("returns the SAME array reference when nothing changed (no persist, no re-render)", () => {
    expect(applyPageDefaultWorkingDir(PAGES, "op-a", undefined)).toBe(PAGES);
    const set = applyPageDefaultWorkingDir(PAGES, "op-a", ROOT);
    expect(applyPageDefaultWorkingDir(set, "op-a", ROOT)).toBe(set);
    // Unknown page id is a no-op, never a throw.
    expect(applyPageDefaultWorkingDir(PAGES, "ghost", ROOT)).toBe(PAGES);
  });
});

describe("resolveProjectPage (dangling terminal_page_id tolerance)", () => {
  // The binding lives in Rust `settings.json`; the pages live in
  // `instanceStorage` (localStorage, port-namespaced) which Rust cannot read.
  // A bound id naming a page that does not exist in THIS window is therefore
  // NORMAL (plan §4/§12) and must never fail an activation.
  const PAGES: TerminalPageConfig[] = [DEFAULT, { id: "bound", name: "Pizzeria", createdAt: 100 }];
  const ROOT = "D:\\projects\\pizzeria";
  const mint = () => "minted-uuid";

  it("returns the existing page when the bound id resolves", () => {
    const out = resolveProjectPage(PAGES, "bound", "Papa's Pizzeria", undefined, mint);
    expect(out).toMatchObject({ pageId: "bound", created: false });
    expect(out.pages).toBe(PAGES); // nothing to persist
  });

  it("updates the existing page's defaultWorkingDir without renaming it", () => {
    const out = resolveProjectPage(PAGES, "bound", "Papa's Pizzeria", ROOT, mint);
    expect(out.created).toBe(false);
    const page = out.pages.find((p) => p.id === "bound")!;
    expect(page.defaultWorkingDir).toBe(ROOT);
    // The operator's own page name is never overwritten by the project name.
    expect(page.name).toBe("Pizzeria");
  });

  it("never CLEARS an existing page default when no root is supplied", () => {
    // "no root given" means "leave it alone" — resolving a project page must
    // not silently unpin a page whose cwd is already set.
    const pinned = resolveProjectPage(PAGES, "bound", "Papa's Pizzeria", ROOT, mint).pages;
    const out = resolveProjectPage(pinned, "bound", "Papa's Pizzeria", undefined, mint);
    expect(out.pages).toBe(pinned);
    expect(out.pages.find((p) => p.id === "bound")!.defaultWorkingDir).toBe(ROOT);
  });

  it("re-creates a DANGLING bound id under the same id, named after the project", () => {
    const out = resolveProjectPage(PAGES, "gone-from-this-window", "Papa's Pizzeria", ROOT, mint);
    // Same id → the binding stays stable across windows instead of forking.
    expect(out.pageId).toBe("gone-from-this-window");
    expect(out.created).toBe(true);
    const page = out.pages.find((p) => p.id === "gone-from-this-window")!;
    expect(page.name).toBe("Papa's Pizzeria");
    expect(page.defaultWorkingDir).toBe(ROOT);
    // Existing pages survive.
    expect(out.pages.slice(0, 2)).toEqual(PAGES);
  });

  it("mints a fresh id when the project has no binding yet", () => {
    for (const bound of [undefined, null, "", "   "]) {
      const out = resolveProjectPage(PAGES, bound, "Papa's Pizzeria", ROOT, mint);
      expect(out).toMatchObject({ pageId: "minted-uuid", created: true });
    }
  });

  it("is idempotent when re-resolved with the id it just reported", () => {
    // This is exactly what `ensureProjectPage` does: resolve against the ref,
    // then re-resolve inside the `setPages` updater pinned to the reported id.
    const first = resolveProjectPage(PAGES, null, "Papa's Pizzeria", ROOT, mint);
    const second = resolveProjectPage(first.pages, first.pageId, "Papa's Pizzeria", ROOT, mint);
    expect(second.pageId).toBe(first.pageId);
    expect(second.created).toBe(false);
    expect(second.pages).toBe(first.pages);
  });

  it("falls back to a generic page name when the project has none", () => {
    const out = resolveProjectPage(PAGES, null, "   ", undefined, mint);
    expect(out.pages.find((p) => p.id === "minted-uuid")!.name).toBe("Project");
  });

  it("omits defaultWorkingDir entirely when no root is supplied", () => {
    const out = resolveProjectPage(PAGES, null, "Papa's Pizzeria", undefined, mint);
    expect("defaultWorkingDir" in out.pages.find((p) => p.id === "minted-uuid")!).toBe(false);
  });
});

describe("page persistence round-trip (defaultWorkingDir)", () => {
  // `loadPages`/`savePages` go through `instanceStorage` → JSON in
  // localStorage. vitest's environment is "node", so stub the global the same
  // way the webview provides it.
  beforeEach(() => {
    const store = new Map<string, string>();
    (globalThis as Record<string, unknown>).localStorage = {
      getItem: (k: string) => store.get(k) ?? null,
      setItem: (k: string, v: string) => void store.set(k, v),
      removeItem: (k: string) => void store.delete(k),
      key: (i: number) => [...store.keys()][i] ?? null,
      get length() {
        return store.size;
      },
      clear: () => store.clear(),
    };
  });

  it("round-trips defaultWorkingDir through save → load unchanged", () => {
    const saved: TerminalPageConfig[] = [
      {
        id: "op-a",
        name: "Pizzeria",
        createdAt: 100,
        defaultWorkingDir: "D:\\projects\\pizzeria",
        origin: "operator",
      },
    ];
    instanceStorage.setJSON(PAGES_STORAGE_KEY, saved);
    expect(loadPages()).toEqual(saved);
  });

  it("loads a page persisted WITHOUT the field (pre-projects layout) unchanged", () => {
    const legacy = [{ id: "op-a", name: "My Work", createdAt: 100 }];
    instanceStorage.setJSON(PAGES_STORAGE_KEY, legacy);
    const loaded = loadPages();
    // Unchanged but for the legacy origin classification (plan 2026-11-05
    // Phase 6): an operator-named page is `operator`.
    expect(loaded).toEqual([{ ...legacy[0], origin: "operator" }]);
    expect(loaded[0].defaultWorkingDir).toBeUndefined();
    // …and a spawn on such a page behaves exactly as before the field existed.
    expect(resolveSpawnWorkingDir(undefined, loaded[0].defaultWorkingDir)).toBeNull();
  });

  it("still injects the implicit default page when nothing is persisted", () => {
    expect(loadPages()).toEqual([{ id: "default", name: "Terminal", createdAt: 0 }]);
  });
});

describe("emptyPageIds (close empty tabs)", () => {
  const a: TerminalPageConfig = { id: "a", name: "A", createdAt: 1 };
  const b: TerminalPageConfig = { id: "b", name: "B", createdAt: 2 };
  const c: TerminalPageConfig = { id: "c", name: "C", createdAt: 3 };

  it("returns only pages with no live or restorable session", () => {
    expect(emptyPageIds([a, b, c], new Set(["b"]))).toEqual(["a", "c"]);
  });

  it("never selects the internal default page", () => {
    expect(emptyPageIds([DEFAULT, a, b], new Set(["b"]))).toEqual(["a"]);
  });

  it("keeps the first page when every page is empty", () => {
    expect(emptyPageIds([a, b, c], new Set())).toEqual(["b", "c"]);
  });

  it("returns nothing when all pages are occupied", () => {
    expect(emptyPageIds([a, b], new Set(["a", "b"]))).toEqual([]);
  });
});

describe("useTerminalPages allPages vs pages (the list-pages roster)", () => {
  // A one-render harness: no React Testing Library here, so the hook runs
  // inside `renderToStaticMarkup` and its return value is captured. State
  // initializers and memos run on that render (effects do not), which is
  // exactly where `allPages` (from storage) and `pages` (minus bound pages)
  // are computed.
  beforeEach(() => {
    const store = new Map<string, string>();
    (globalThis as Record<string, unknown>).localStorage = {
      getItem: (k: string) => store.get(k) ?? null,
      setItem: (k: string, v: string) => void store.set(k, v),
      removeItem: (k: string) => void store.delete(k),
      key: (i: number) => [...store.keys()][i] ?? null,
      get length() {
        return store.size;
      },
      clear: () => store.clear(),
    };
  });

  function renderUseTerminalPages(): ReturnType<typeof useTerminalPages> {
    let out: ReturnType<typeof useTerminalPages> | null = null;
    function Probe() {
      out = useTerminalPages();
      return null;
    }
    renderToStaticMarkup(createElement(Probe));
    expect(out).not.toBeNull();
    return out!;
  }

  it("keeps a page bound to a pop-out in allPages while pages drops it", () => {
    instanceStorage.setJSON(PAGES_STORAGE_KEY, [
      { id: "p-docked", name: "docked work", createdAt: 1 },
      { id: "p-popped", name: "popped work", createdAt: 2 },
    ]);
    setPageBindings({ "p-popped": "terminal-popout-3" });

    const hook = renderUseTerminalPages();

    expect(hook.allPages.map((p) => p.id)).toEqual(["p-docked", "p-popped"]);
    expect(hook.allPages.map((p) => p.name)).toEqual(["docked work", "popped work"]);
    expect(hook.pages.map((p) => p.id)).toEqual(["p-docked"]);
    expect(hook.boundPages).toEqual({ "p-popped": "terminal-popout-3" });
  });
});

describe("isSpawnGroupPageId", () => {
  it("accepts every runner group prefix with a positive page number", () => {
    for (const id of ["post-merge-1", "pr-3", "impl-12", "fixer-1", "stewards-1", "checks-2", "resume-1", "spawned-9"]) {
      expect(isSpawnGroupPageId(id)).toBe(true);
    }
  });

  it("rejects uuids, the default page, unknown prefixes and page 0", () => {
    for (const id of [
      "default",
      "3f2b8c1e-9a4d-4e2f-b1c7-123456789012",
      "minted-1",
      "post-merge-0",
      "post-merge-",
      "post-merge-runner#1863",
    ]) {
      expect(isSpawnGroupPageId(id)).toBe(false);
    }
  });
});
