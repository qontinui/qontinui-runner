/**
 * What to write behind a saved screen, before anything else prints into the same pane.
 *
 * The program that printed it was ended, possibly in the middle of a sequence and in full
 * screen. Without this the new program would draw into the full screen of the old one, and
 * mouse movements would be typed into it. In this order:
 *
 * - end a held-back frame (`?2026`), which also draws it. A cut sequence ends at any ESC;
 * - leave the full screen. That puts the cursor back where the shell had it. Where there is
 *   none to leave it would move the cursor as well, so the position is saved first (`ESC 7`);
 * - reset the modes (`CSI ! p`) and the mouse reports, which that leaves alone.
 *
 * @param bracketedPaste whether the program that runs in the pane NOW asked for bracketed
 * paste. It may have done so before the saved screen was written.
 */
export function leaveSavedScreen(bracketedPaste: boolean): string {
  return (
    "\x1b[?2026l\x1b7\x1b[?1049l\x1b[!p" +
    "\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l" +
    (bracketedPaste ? "\x1b[?2004h" : "")
  );
}
