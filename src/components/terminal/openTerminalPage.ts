import { TERMINAL_OPEN_PAGE_EVENT } from "./commands/orchestrateCommand";
import { id8 } from "./paneLabel";

/** Makes a page the active one (`useTerminalPages` listens). */
export function openTerminalPage(pageId: string): void {
  window.dispatchEvent(
    new CustomEvent(TERMINAL_OPEN_PAGE_EVENT, { detail: { pageId, name: `Page ${id8(pageId)}` } }),
  );
}
