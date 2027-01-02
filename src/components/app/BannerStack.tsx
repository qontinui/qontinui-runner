import type { ReactNode } from "react";

/**
 * The one place for the app's centred banners: a column in the page flow under
 * the status bar. Banners stack below each other and push the page down, so
 * none can cover another, the terminal page tabs or a terminal.
 *
 * A banner rendered here sets no position of its own. With no banner showing
 * the stack takes no space.
 */
export function BannerStack({ children }: { children: ReactNode }) {
  return (
    <div
      data-ui-bridge-id="app.banner-stack"
      className="shrink-0 flex flex-col items-center gap-2 px-4 py-2 empty:hidden"
    >
      {children}
    </div>
  );
}
