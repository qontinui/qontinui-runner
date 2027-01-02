// @vitest-environment jsdom
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { EmptyTerminalPage } from "./EmptyTerminalPage";
import type { RestoreFailure } from "./restoreBook";

function line(what: RestoreFailure["what"] | null, restored: boolean, waiting = false) {
  const host = document.createElement("div");
  host.innerHTML = renderToStaticMarkup(
    <EmptyTerminalPage
      failure={what ? { what, cause: "ipc down" } : undefined}
      restored={restored}
      waiting={waiting}
    />,
  );
  const el = host.querySelector('[data-ui-bridge-id="terminal-page-empty"]');
  return { text: el?.textContent, title: el?.getAttribute("title") };
}

describe("a terminal page without panes", () => {
  it.each([
    [
      "terminals-unlisted",
      "Your running sessions could not be listed. This does not stop them. Trying again...",
    ],
    ["sessions-unread", "Your saved sessions could not be read. Trying again..."],
    [
      "restore-failed",
      "The sessions of this page could not be restored. To start a new one, press Ctrl+Shift+T or click +.",
    ],
  ] as const)("says what failed (%s), whether or not the restore counts as done", (what, text) => {
    for (const restored of [true, false]) {
      expect(line(what, restored)).toEqual({ text, title: "ipc down" });
    }
  });

  it("says that its sessions wait, and how to open a terminal meanwhile", () => {
    expect(line(null, true, true).text).toBe(
      "Saved session tabs are not restored for now — they wait, nothing is lost. To open a terminal, press Ctrl+Shift+T or click +.",
    );
    expect(line("sessions-unread", false, true).text).toContain("could not be read");
  });

  it("says that it is empty only when its restore has ended without a failure", () => {
    expect(line(null, true)).toEqual({
      text: "No terminals open. Press Ctrl+Shift+T or click + to create one.",
      title: null,
    });
    expect(line(null, false).text).toBe("Loading terminals...");
  });
});
