import {
  findByTextPrimitive,
  clickByTextPrimitive,
  clickBySelectorPrimitive,
} from "@qontinui/ui-bridge/control";
import { REDACTED_VALUE, isContentRedacted } from "@qontinui/ui-bridge";
import type { FindByTextHit, ClickEcho } from "@qontinui/ui-bridge/control";

/**
 * The relay's `find_by_text` / `click_by_text` / `click_by_selector` requests,
 * answered by the SDK's §4.6-gated primitives.
 *
 * The runner used to carry private copies that matched on raw `textContent`
 * and echoed it back, so text inside a `data-bridge-redact="true"` boundary was
 * served in cleartext. The primitives drop content-redacted hits and scrub the
 * click echo, so one choke point owns the verdict.
 */
export type TextActionOutcome<T> =
  | { success: true; data: T }
  | { success: false; error: string; code?: string };

function outcome<T>(
  result: { ok: true; data: T } | { ok: false; error: string; code: string },
): TextActionOutcome<T> {
  return result.ok
    ? { success: true, data: result.data }
    : { success: false, error: result.error, code: result.code };
}

/**
 * The SDK `CSS.escape`s `tag` (it is a tag NAME), so the documented default
 * `"*"` would select an element literally named `*` in a real browser and
 * match nothing. `"*"` and empty both mean "any tag".
 */
function tagName(tag: string | undefined): string | undefined {
  return tag && tag !== "*" ? tag : undefined;
}

/** Scroll into view, then click: what the direct HTTP handler's JS twin did. */
function scrollAndClick(el: HTMLElement): void {
  el.scrollIntoView({ block: "center" });
  el.click();
}

export function runFindByTextRequest(params: {
  text?: string;
  tag?: string;
  exact?: boolean;
}): TextActionOutcome<FindByTextHit[]> {
  return outcome(
    findByTextPrimitive(params.text, {
      tag: tagName(params.tag),
      exact: params.exact ?? undefined,
    }),
  );
}

/**
 * Same rule as the HTTP door's `validate_index_param`: absent or `null` means
 * "no index"; anything but a non-negative integer is refused, naming it. The
 * SDK only tests `index > 0`, so `-1` would silently click the first match.
 */
function invalidIndex(index: unknown): TextActionOutcome<never> | null {
  if (index === undefined || index === null) return null;
  if (typeof index === "number" && Number.isInteger(index) && index >= 0) return null;
  return {
    success: false,
    error: `'index' must be a non-negative integer, got ${JSON.stringify(index)}`,
    code: "INVALID_PARAMS",
  };
}

export function runClickByTextRequest(params: {
  text?: string;
  tag?: string;
  exact?: boolean;
  index?: unknown;
}): TextActionOutcome<{ clicked: true; element: ClickEcho }> {
  // The HTTP door refuses `index` here; the relay door must not quietly
  // click a different element than the caller asked for.
  if (params.index !== undefined && params.index !== null) {
    return {
      success: false,
      error:
        "'index' is not supported on click-by-text (the first match is clicked); use click-by-selector with 'index'",
      code: "INVALID_PARAMS",
    };
  }
  return outcome(
    clickByTextPrimitive(
      params.text,
      { tag: tagName(params.tag), exact: params.exact ?? undefined },
      scrollAndClick,
    ),
  );
}

export function runClickBySelectorRequest(params: {
  selector?: string;
  index?: unknown;
}): TextActionOutcome<{ clicked: true; element: ClickEcho }> {
  const bad = invalidIndex(params.index);
  if (bad) return bad;
  return outcome(
    clickBySelectorPrimitive(
      params.selector,
      (params.index as number | null | undefined) ?? undefined,
      scrollAndClick,
    ),
  );
}

/** Text of `el` with every `data-bridge-redact` subtree left out. */
function textOutsideBoundaries(el: HTMLElement): string {
  if (!el.querySelector('[data-bridge-redact="true"]')) return el.textContent ?? "";
  let out = "";
  const walk = (node: Node): void => {
    for (const child of Array.from(node.childNodes)) {
      if (child.nodeType === Node.TEXT_NODE) out += child.textContent ?? "";
      else if (child.nodeType === Node.ELEMENT_NODE) {
        if ((child as Element).getAttribute("data-bridge-redact") === "true") continue;
        walk(child);
      }
    }
  };
  walk(el);
  return out;
}

/**
 * An element's `textContent` with §4.6 applied: `REDACTED_VALUE` when the
 * element sits inside a `data-bridge-redact` boundary, and a container's text
 * keeps its redacted subtrees out. For call sites that echo or compare
 * caller-selected text and are not a find/click primitive.
 */
export function scrubbedTextContent(el: HTMLElement | null | undefined): string {
  if (!el) return "";
  return isContentRedacted(el) ? REDACTED_VALUE : textOutsideBoundaries(el);
}

/** An attribute read that yields `REDACTED_VALUE` inside a redaction boundary. */
export function scrubbedAttribute(
  el: HTMLElement | null | undefined,
  name: string,
): string | undefined {
  const raw = el?.getAttribute(name) ?? undefined;
  if (raw === undefined || !el) return undefined;
  return isContentRedacted(el) ? REDACTED_VALUE : raw;
}
