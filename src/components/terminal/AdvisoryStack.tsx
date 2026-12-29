/**
 * Single owner of the terminal UI's top-right advisory corner.
 *
 * Finding c91550f0 (post-merge follow-up to #1633): `MidSessionToast`,
 * `HoldingLockBanner`, `WaitingLockBanner`, `SessionFailureBanner` and
 * `SessionRecoveryBanner` each self-positioned at `absolute top-2 right-2
 * z-30` inside DIFFERENT positioned ancestors (`App.tsx`'s `<main>` for
 * `SessionRecoveryBanner`, `TerminalPage`'s zone container for the other
 * four) and are NOT mutually exclusive with each other — the only exclusive
 * pair is Holding vs Waiting. Two showing at once render superimposed, so
 * one hides the other's identifying text (holder names, file basenames,
 * session names) — exactly what served policy `ux-priorities`
 * `no-widget-may-hide-identifying-text` forbids.
 *
 * `AdvisoryStackProvider` mounts ONE `position: fixed` container near the
 * app root; `AdvisorySlot` portals a banner's content into it from wherever
 * that banner actually lives in the tree, so its users stay unaware of each
 * other while never sharing a corner unstacked. `fixed` rather than
 * `absolute`: the slots live in different positioned ancestors, and a
 * viewport anchor is the only one all of them agree on regardless of which
 * container they render from.
 *
 * A sixth banner, `DeconflictAdvisoryBanner`, joined as a #1683 follow-up —
 * it wasn't one of the five c91550f0 originally named, but it shares the
 * same top-right corner and the same failure mode, so it gets the same
 * guarantee.
 *
 * The container anchors 80 px down (`top-20`), not `top-2`: unlike the `absolute`
 * positioning it replaced (which was relative to `App.tsx`'s `<main>`, itself
 * already offset below the always-rendered `StatusIndicator` bar), `fixed`
 * anchors to the viewport directly, so `top-2` would sit the stack inside —
 * not below — that bar. `StatusIndicator.tsx`'s own fixed error overlay in
 * the same corner already established `top-20` as this app's clearance
 * value for a viewport-anchored top-right element; this stack reuses it
 * rather than inventing a second one. While the OS health banner is up the
 * stack starts below it (`lib/belowOsHealthBanner`).
 *
 * `AdvisorySlot` degrades to an in-place render when no provider is mounted
 * above it (an isolated component test rendering a banner directly, with no
 * `AdvisoryStackProvider` in the tree) — using the stack is production
 * wiring's choice, not a requirement the component enforces on its callers.
 */

import { createContext, useContext, useState, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { useUIElement } from "@qontinui/ui-bridge";
import { belowOsHealthBanner } from "@/lib/belowOsHealthBanner";

// `undefined` = no provider mounted above (fall back to an in-place render).
// `null` = a provider is mounted but its container node has not attached yet.
// `HTMLDivElement` = the portal target is ready.
const AdvisoryStackContext = createContext<HTMLDivElement | null | undefined>(undefined);

export function AdvisoryStackProvider({ children }: { children: ReactNode }) {
  const [node, setNode] = useState<HTMLDivElement | null>(null);

  // Registered so an automated occlusion sweep can name the STACK as the
  // occluder, not just the things beneath it — the same reasoning
  // `ZoneMinimap.tsx` records for itself.
  const { ref } = useUIElement({
    id: "terminal-advisory-stack",
    type: "generic",
    label: "Advisory banner stack",
  });

  return (
    <AdvisoryStackContext.Provider value={node}>
      {children}
      <div
        ref={(el) => {
          ref(el);
          setNode(el);
        }}
        data-ui-bridge-id="terminal.advisory-stack"
        className="fixed right-2 z-30 flex flex-col items-end gap-2 pointer-events-none"
        style={{ top: belowOsHealthBanner(80) }}
      />
    </AdvisoryStackContext.Provider>
  );
}

export function AdvisorySlot({ children }: { children: ReactNode }) {
  const node = useContext(AdvisoryStackContext);

  if (node === undefined) {
    // No provider in the tree — e.g. a component test that renders a banner
    // directly. Render in place so existing tests keep seeing exactly the
    // DOM they already assert on.
    return <>{children}</>;
  }

  if (node === null) return null; // provider mounted, container ref not attached yet

  return createPortal(<div className="pointer-events-auto">{children}</div>, node);
}
