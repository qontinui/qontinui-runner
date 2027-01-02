/**
 * The terminal page this window is bound to, from its `?page=<id>` URL, or
 * `null` for a window that is bound to none (the main window, and a pop-out
 * opened without a page).
 *
 * A bound window (`terminal_windows.rs` sets the parameter when a page is popped
 * out) is a detached view of ONE terminal page: it shows that page and nothing
 * else, never changes the shared page list or active-page key, has no
 * navigation, and never changes or stores a tab.
 */
export function readPinnedPageId(): string | null {
  try {
    const v = new URLSearchParams(window.location.search).get("page");
    return v && v.trim() ? v : null;
  } catch {
    return null;
  }
}
