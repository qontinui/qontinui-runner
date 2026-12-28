// @vitest-environment jsdom
/**
 * The relay find_by_text / click_by_text / click_by_selector requests keep the
 * SDK's §4.6 contract: text inside a `data-bridge-redact` boundary is never
 * matched or echoed.
 */

import { describe, it, expect, afterEach, vi } from "vitest";
import { REDACTED_VALUE } from "@qontinui/ui-bridge";
import {
  runFindByTextRequest,
  runClickByTextRequest,
  runClickBySelectorRequest,
  scrubbedTextContent,
  scrubbedAttribute,
} from "./textActionRequests";

// jsdom ships no `CSS.escape`, which the SDK's text matcher calls.
if (typeof globalThis.CSS === "undefined") {
  (globalThis as unknown as { CSS: { escape: (v: string) => string } }).CSS = {
    escape: (v: string) => v.replace(/[^a-zA-Z0-9_-]/g, "\\$&"),
  };
}

afterEach(() => {
  document.body.innerHTML = "";
});

function mount(html: string): void {
  const host = document.createElement("div");
  host.innerHTML = html;
  document.body.appendChild(host);
  // jsdom has no layout engine.
  HTMLElement.prototype.scrollIntoView = vi.fn();
}

describe("find_by_text §4.6", () => {
  it("drops a hit inside a redaction boundary and keeps a plain one", () => {
    mount(
      `<button id="a">Open sesame</button><section data-bridge-redact="true"><button id="b">Open sesame secret-9</button></section>`,
    );
    const r = runFindByTextRequest({ text: "open sesame", tag: "button" });
    expect(r.success).toBe(true);
    if (!r.success) return;
    expect(r.data).toHaveLength(1);
    expect(JSON.stringify(r)).not.toContain("secret-9");
  });

  it("requires text", () => {
    expect(runFindByTextRequest({})).toMatchObject({ success: false, code: "INVALID_PARAMS" });
  });
});

describe("click_by_text §4.6", () => {
  it("clicks a plain element and echoes its text", async () => {
    mount(`<button id="a">Go now</button>`);
    const onClick = vi.fn();
    document.getElementById("a")!.addEventListener("click", onClick);
    const r = await runClickByTextRequest({ text: "go now", tag: "button" });
    expect(onClick).toHaveBeenCalledTimes(1);
    expect(r.success && r.data.element.text).toBe("Go now");
  });

  it("never echoes text from inside a boundary", async () => {
    mount(`<section data-bridge-redact="true"><button>Reveal token-7</button></section>`);
    const r = await runClickByTextRequest({ text: "reveal", tag: "button" });
    expect(JSON.stringify(r)).not.toContain("token-7");
  });

  it("a miss is an ELEMENT_NOT_FOUND error", async () => {
    expect(await runClickByTextRequest({ text: "nothing here" })).toMatchObject({
      success: false,
      code: "ELEMENT_NOT_FOUND",
    });
  });
});

describe("click_by_selector §4.6", () => {
  it("scrubs the echo of a clicked element inside a boundary", async () => {
    mount(`<section data-bridge-redact="true"><button id="s">pw-hunter2</button></section>`);
    const r = await runClickBySelectorRequest({ selector: "#s", index: null });
    expect(r.success).toBe(true);
    expect(JSON.stringify(r)).not.toContain("hunter2");
    expect(r.success && r.data.element.text).toBe(REDACTED_VALUE);
  });

  it("requires a selector", async () => {
    expect(await runClickBySelectorRequest({})).toMatchObject({
      success: false,
      code: "INVALID_PARAMS",
    });
  });

  it("refuses an index that is not a non-negative integer, clicking nothing", async () => {
    mount(`<button class="b">one</button><button class="b">two</button>`);
    const onClick = vi.fn();
    for (const b of Array.from(document.querySelectorAll(".b"))) {
      b.addEventListener("click", onClick);
    }
    for (const bad of [-1, 1.5, "1", true]) {
      const r = await runClickBySelectorRequest({ selector: ".b", index: bad });
      expect(r).toMatchObject({ success: false, code: "INVALID_PARAMS" });
      if (!r.success) expect(r.error).toContain("index");
    }
    expect(onClick).not.toHaveBeenCalled();
  });

  it("clicks the indexed match for a valid index", async () => {
    mount(`<button class="b">one</button><button class="b">two</button>`);
    const r = await runClickBySelectorRequest({ selector: ".b", index: 1 });
    expect(r.success && r.data.element.text).toBe("two");
  });
});

describe("click_by_text index", () => {
  it("refuses index, as the HTTP door does, and clicks nothing", async () => {
    mount(`<button id="a">Go now</button>`);
    const onClick = vi.fn();
    document.getElementById("a")!.addEventListener("click", onClick);
    const r = await runClickByTextRequest({ text: "go now", tag: "button", index: 0 });
    expect(r).toMatchObject({ success: false, code: "INVALID_PARAMS" });
    expect(onClick).not.toHaveBeenCalled();
  });
});

describe("a click the SDK refuses", () => {
  it("answers why on both doors, clicking nothing", async () => {
    mount(`<button id="a" disabled>Go now</button>`);
    const el = document.getElementById("a")!;
    const onPress = vi.fn();
    el.addEventListener("pointerdown", onPress);
    el.addEventListener("click", onPress);
    for (const r of [
      await runClickByTextRequest({ text: "go now", tag: "button" }),
      await runClickBySelectorRequest({ selector: "#a" }),
    ]) {
      expect(r).toMatchObject({ success: false, code: "UB-ELEM-DISABLED" });
    }
    expect(onPress).not.toHaveBeenCalled();
  });
});

describe("click position", () => {
  function box(el: HTMLElement): void {
    el.getBoundingClientRect = () =>
      ({
        left: 100,
        top: 50,
        width: 40,
        height: 20,
        right: 140,
        bottom: 70,
        x: 100,
        y: 50,
      }) as DOMRect;
  }

  it("click_by_text scrolls, then sends the pointer sequence at position", async () => {
    mount(`<button id="a">Go now</button>`);
    const el = document.getElementById("a")!;
    box(el);
    const seen: string[] = [];
    el.scrollIntoView = vi.fn(() => {
      seen.push("scroll");
    });
    let at: [number, number] | null = null;
    for (const t of ["pointerdown", "mousedown", "pointerup", "mouseup", "click"]) {
      el.addEventListener(t, (e) => {
        seen.push(t);
        if (t === "click") at = [(e as MouseEvent).clientX, (e as MouseEvent).clientY];
      });
    }
    const r = await runClickByTextRequest({
      text: "go now",
      tag: "button",
      position: { x: 3, y: 7 },
    });
    expect(r.success).toBe(true);
    expect(el.scrollIntoView).toHaveBeenCalledWith({ block: "center" });
    expect(seen).toEqual(["scroll", "pointerdown", "mousedown", "pointerup", "mouseup", "click"]);
    expect(at).toEqual([103, 57]);
  });

  it("click_by_selector without position aims at the centre", async () => {
    mount(`<button id="s">x</button>`);
    const el = document.getElementById("s")!;
    box(el);
    let at: [number, number] | null = null;
    el.addEventListener("click", (e) => {
      at = [(e as MouseEvent).clientX, (e as MouseEvent).clientY];
    });
    expect((await runClickBySelectorRequest({ selector: "#s", position: null })).success).toBe(
      true,
    );
    expect(at).toEqual([120, 60]);
  });

  it("refuses a malformed position on both doors, clicking nothing", async () => {
    mount(`<button id="a">Go now</button>`);
    const onClick = vi.fn();
    document.getElementById("a")!.addEventListener("click", onClick);
    for (const bad of [
      { x: 1 },
      { x: "1", y: 2 },
      { x: NaN, y: 0 },
      { x: 0, y: Infinity },
      [1, 2],
      5,
      "c",
    ]) {
      const a = await runClickByTextRequest({ text: "go now", position: bad });
      const b = await runClickBySelectorRequest({ selector: "#a", position: bad });
      for (const r of [a, b]) {
        expect(r).toMatchObject({ success: false, code: "INVALID_PARAMS" });
        if (!r.success) expect(r.error).toContain("position");
      }
    }
    expect(onClick).not.toHaveBeenCalled();
  });
});

describe("click gates", () => {
  it("both doors refuse a disabled target, clicking nothing", async () => {
    mount(`<button id="d" disabled>Go now</button>`);
    const onClick = vi.fn();
    document.getElementById("d")!.addEventListener("click", onClick);
    const a = await runClickByTextRequest({ text: "go now", tag: "button" });
    const b = await runClickBySelectorRequest({ selector: "#d" });
    for (const r of [a, b]) {
      expect(r).toMatchObject({ success: false, code: "UB-ELEM-DISABLED" });
    }
    expect(onClick).not.toHaveBeenCalled();
  });
});

describe("scrub helpers", () => {
  it("a container's text keeps its redacted subtrees out", () => {
    mount(`<main id="m">hello <section data-bridge-redact="true">token-7</section> world</main>`);
    const t = scrubbedTextContent(document.getElementById("m")!);
    expect(t).toBe("hello  world");
    expect(t).not.toContain("token-7");
  });

  it("scrubbedTextContent / scrubbedAttribute redact inside a boundary only", () => {
    mount(
      `<p id="p" aria-label="plain">visible</p><section data-bridge-redact="true"><p id="q" aria-label="secret-aria">secret</p></section>`,
    );
    const p = document.getElementById("p")!;
    const q = document.getElementById("q")!;
    expect(scrubbedTextContent(p)).toBe("visible");
    expect(scrubbedTextContent(q)).toBe(REDACTED_VALUE);
    expect(scrubbedAttribute(p, "aria-label")).toBe("plain");
    expect(scrubbedAttribute(q, "aria-label")).toBe(REDACTED_VALUE);
    expect(scrubbedAttribute(p, "title")).toBeUndefined();
  });
});
