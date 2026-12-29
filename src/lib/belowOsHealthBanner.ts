/**
 * Keeps overlays that are pinned to the top of the window from covering the
 * OS health banner's text (served policy `ux-priorities`
 * `no-widget-may-hide-identifying-text`).
 *
 * The banner is in the layout flow under the status bar. Overlays pinned with
 * `position: fixed` do not know it is there, so it publishes its bottom edge as
 * a CSS variable and they all move down by it, which keeps their distance from
 * each other. With no banner up the variable is unset and every overlay sits
 * where it always did.
 */

const BOTTOM_VAR = "--os-health-banner-bottom";

/** CSS `top` for a fixed overlay that otherwise sits `restPx` down. */
export function belowOsHealthBanner(restPx: number): string {
  return `calc(${restPx}px + var(${BOTTOM_VAR}, 0px))`;
}

/**
 * Publish `banner`'s bottom edge until the returned function is called. The
 * element after it is watched too: it shrinks when anything above it grows,
 * which moves the banner without resizing it.
 */
export function publishOsHealthBannerBottom(banner: HTMLElement): () => void {
  const root = document.documentElement;
  const publish = () => {
    const bottom = Math.ceil(banner.getBoundingClientRect().bottom);
    root.style.setProperty(BOTTOM_VAR, `${bottom}px`);
  };
  publish();
  const observer = typeof ResizeObserver === "undefined" ? null : new ResizeObserver(publish);
  observer?.observe(banner);
  if (banner.nextElementSibling) observer?.observe(banner.nextElementSibling);
  return () => {
    observer?.disconnect();
    root.style.removeProperty(BOTTOM_VAR);
  };
}
