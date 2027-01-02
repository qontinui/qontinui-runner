/** The look shared by the app's Radix dropdown menus. */

export const MENU_ITEM_CLASS =
  "flex items-center gap-2 px-3 py-1.5 text-sm rounded-md cursor-pointer outline-hidden " +
  "data-[highlighted]:bg-muted/50 transition-colors";

export const MENU_CONTENT_CLASS =
  "z-50 min-w-[240px] max-h-[var(--radix-dropdown-menu-content-available-height)] overflow-y-auto " +
  "bg-popover text-popover-foreground border border-border rounded-lg shadow-xl p-1";
