/**
 * NavigationSwitch.tsx
 *
 * The runner's navigation: a Terminal / Settings switch at the left end of the
 * status bar, and a third button, More, for the pages the feature disclosures
 * reveal.
 *
 * A window bound to one terminal page does not mount it — see
 * `useAppNavigation`'s `isPagePinned`.
 */

import { useMemo } from "react";
import * as DropdownMenu from "@radix-ui/react-dropdown-menu";
import { Bot, Check, ChevronDown, Eye, Settings, Terminal, type LucideIcon } from "lucide-react";
import { useNavigationItem } from "@qontinui/navigation";

import { resolveExternalTabId, type MainTabId } from "@/components/app/tab-types";
import { isSettingsTabId } from "@/components/settings/settings-tabs";
import { MENU_CONTENT_CLASS, MENU_ITEM_CLASS } from "@/components/ui/menuStyles";
import { useFeatureDisclosure } from "@/contexts/FeatureDisclosureContext";
import { useProductMode, type ProductMode } from "@/contexts/ProductModeContext";
import { NavIcon } from "./NavIcon";
import { activeMoreItem, buildMoreGroups, type MoreGroup, type MoreItem } from "./navModel";

const BUTTON_CLASS =
  "flex shrink-0 items-center gap-1.5 px-2.5 py-1 rounded-md text-sm font-medium whitespace-nowrap " +
  "transition-colors outline-hidden focus-visible:ring-2 focus-visible:ring-primary";

/**
 * Who changed the tab: the operator at the screen, or an agent through a
 * registered UI Bridge action. Only the first may move the keyboard focus.
 */
export type TabChangeSource = "operator" | "automation";

type SelectHandler = (source: TabChangeSource) => void;

function stateClass(isCurrent: boolean): string {
  return isCurrent
    ? "bg-primary/15 text-primary"
    : "text-muted-foreground hover:text-foreground hover:bg-muted/30";
}

/**
 * Route one raw navigation id to a tab.
 *
 * This is the nav-to-tab boundary: the ids come from a shared registry, typed
 * `string`, and one with no runner tab would render a blank page. It is
 * refused, loudly, instead.
 */
export function selectTab(rawId: string, onTabChange: (tab: MainTabId) => void): void {
  const resolved = resolveExternalTabId(rawId);
  if (!resolved) {
    console.error(
      `[NavigationSwitch] navigation item id "${rawId}" is not a known tab (not in MainTabId and not a known alias). Ignoring the click — fix the @qontinui/navigation item id.`,
    );
    return;
  }
  if (resolved !== rawId) {
    console.warn(
      `[NavigationSwitch] navigation item id "${rawId}" resolved to tab "${resolved}" through a legacy alias — the @qontinui/navigation item id should be updated.`,
    );
  }
  onTabChange(resolved);
}

/** What the count says in words, or `null` when there is nothing to say. */
export function needsOperatorText(count: number | null): string | null {
  if (count === null) return "how many sessions need you is unknown";
  if (count === 0) return null;
  return count === 1 ? "1 session needs you" : `${count} sessions need you`;
}

interface SwitchButtonProps {
  id: "terminal" | "settings";
  label: string;
  description: string;
  icon: LucideIcon;
  isCurrent: boolean;
  onSelect: SelectHandler;
  children?: React.ReactNode;
}

function SwitchButton({
  id,
  label,
  description,
  icon: Icon,
  isCurrent,
  onSelect,
  children,
}: SwitchButtonProps) {
  const item = useMemo(() => ({ id, label, description }), [id, label, description]);
  useNavigationItem(item, () => onSelect("automation"));

  return (
    <button
      type="button"
      data-nav-item={id}
      // The id `useNavigationItem` publishes, stamped on the node. Without the
      // stamp `AutoRegisterProvider` mints a second one from the button's
      // position among its siblings, which drifts as they come and go.
      data-ui-bridge-id={`nav:${id}`}
      data-ui-bridge-persist="true"
      aria-current={isCurrent ? "page" : undefined}
      title={description}
      onClick={() => onSelect("operator")}
      className={`${BUTTON_CLASS} ${stateClass(isCurrent)}`}
    >
      <Icon className="w-4 h-4 shrink-0" aria-hidden="true" />
      <span>{label}</span>
      {children}
    </button>
  );
}

function NeedsOperatorBadge({ count }: { count: number | null }) {
  const text = needsOperatorText(count);
  if (text === null) return null;
  return (
    <span data-ui-bridge-id="nav:terminal-needs-operator" title={text}>
      <span
        aria-hidden="true"
        className={`inline-flex min-w-[18px] justify-center px-1 rounded-full text-xs font-semibold ${
          count === null ? "bg-muted text-muted-foreground" : "bg-amber-500/20 text-amber-400"
        }`}
      >
        {count ?? "?"}
      </span>
      <span className="sr-only">{text}</span>
    </span>
  );
}

function MoreMenuItem({
  item,
  isCurrent,
  onSelect,
}: {
  item: MoreItem;
  isCurrent: boolean;
  onSelect: SelectHandler;
}) {
  useNavigationItem(item, () => onSelect("automation"));

  return (
    <DropdownMenu.Item
      data-nav-item={item.id}
      data-ui-bridge-id={`nav:${item.id}`}
      aria-current={isCurrent ? "page" : undefined}
      title={item.description}
      onSelect={() => onSelect("operator")}
      className={`${MENU_ITEM_CLASS} ${item.parentId ? "pl-9" : ""} ${isCurrent ? "text-primary" : "text-foreground"}`}
    >
      <NavIcon name={item.icon} />
      <span className="flex-1">{item.label}</span>
      {item.hiddenInProd && (
        <span className="text-[9px] font-bold uppercase px-1 py-0.5 rounded bg-muted text-muted-foreground border border-border">
          dev
        </span>
      )}
      {isCurrent && <Check className="w-3.5 h-3.5 shrink-0" aria-hidden="true" />}
    </DropdownMenu.Item>
  );
}

const PRODUCT_MODES: readonly { mode: ProductMode; label: string; icon: LucideIcon }[] = [
  { mode: "ai", label: "AI Dev", icon: Bot },
  { mode: "visual", label: "Visual", icon: Eye },
];

interface MoreMenuProps {
  groups: readonly MoreGroup[];
  activeTab: MainTabId;
  onSelectId: (id: string, source: TabChangeSource) => void;
  productMode: ProductMode;
  onProductModeChange: (mode: ProductMode) => void;
  canSwitchMode: boolean;
}

function MoreMenu({
  groups,
  activeTab,
  onSelectId,
  productMode,
  onProductModeChange,
  canSwitchMode,
}: MoreMenuProps) {
  const current = activeMoreItem(groups, activeTab);

  return (
    <DropdownMenu.Root>
      <DropdownMenu.Trigger asChild>
        <button
          type="button"
          data-ui-bridge-id="nav:more"
          data-ui-bridge-persist="true"
          aria-current={current ? "page" : undefined}
          aria-label={current ? `${current.label}, more pages` : "More pages"}
          className={`${BUTTON_CLASS} ${stateClass(current !== null)}`}
        >
          {current && <NavIcon name={current.icon} />}
          <span>{current?.label ?? "More"}</span>
          <ChevronDown className="w-3.5 h-3.5 shrink-0" aria-hidden="true" />
        </button>
      </DropdownMenu.Trigger>
      <DropdownMenu.Portal>
        <DropdownMenu.Content
          align="start"
          sideOffset={5}
          data-ui-bridge-id="nav:more-menu"
          className={MENU_CONTENT_CLASS}
        >
          {canSwitchMode && (
            <>
              <DropdownMenu.RadioGroup
                aria-label="Product mode"
                value={productMode}
                onValueChange={(next) => onProductModeChange(next as ProductMode)}
              >
                {PRODUCT_MODES.map(({ mode, label, icon: ModeIcon }) => (
                  <DropdownMenu.RadioItem
                    key={mode}
                    value={mode}
                    data-ui-bridge-id={`nav:mode-${mode}`}
                    // Stay open: the mode decides which pages are listed below.
                    onSelect={(e) => e.preventDefault()}
                    className={`${MENU_ITEM_CLASS} ${mode === productMode ? "text-primary" : "text-foreground"}`}
                  >
                    <ModeIcon className="w-4 h-4 shrink-0" aria-hidden="true" />
                    <span className="flex-1">{label}</span>
                    <DropdownMenu.ItemIndicator>
                      <Check className="w-3.5 h-3.5" aria-hidden="true" />
                    </DropdownMenu.ItemIndicator>
                  </DropdownMenu.RadioItem>
                ))}
              </DropdownMenu.RadioGroup>
              {groups.length > 0 && <DropdownMenu.Separator className="h-px bg-border my-1" />}
            </>
          )}
          {groups.map((group) => (
            <DropdownMenu.Group key={group.id} aria-label={group.label}>
              <DropdownMenu.Label className="px-3 pt-2 pb-1 text-xs font-semibold text-muted-foreground">
                {group.label}
              </DropdownMenu.Label>
              {group.items.map((item) => (
                <MoreMenuItem
                  key={item.id}
                  item={item}
                  isCurrent={item.id === activeTab}
                  onSelect={(source) => onSelectId(item.target, source)}
                />
              ))}
            </DropdownMenu.Group>
          ))}
        </DropdownMenu.Content>
      </DropdownMenu.Portal>
    </DropdownMenu.Root>
  );
}

export interface NavigationSwitchViewProps {
  activeTab: MainTabId;
  onTabChange: (tab: MainTabId, source: TabChangeSource) => void;
  /** Sessions that need the operator; `null` while that is unknown. */
  needsOperatorCount: number | null;
  moreGroups: readonly MoreGroup[];
  productMode: ProductMode;
  onProductModeChange: (mode: ProductMode) => void;
  canSwitchMode: boolean;
}

/** The switch for a given set of pages — everything but where they come from. */
export function NavigationSwitchView({
  activeTab,
  onTabChange,
  needsOperatorCount,
  moreGroups,
  productMode,
  onProductModeChange,
  canSwitchMode,
}: NavigationSwitchViewProps) {
  const isSettings = isSettingsTabId(activeTab);
  const select = (id: string, source: TabChangeSource) =>
    selectTab(id, (tab) => onTabChange(tab, source));

  return (
    <nav
      aria-label="Main"
      data-tutorial-id="navigation-switch"
      className="flex shrink-0 items-center gap-1"
    >
      <SwitchButton
        id="terminal"
        label="Terminal"
        description="Your terminals and the sessions running in them"
        icon={Terminal}
        isCurrent={activeTab === "terminal"}
        onSelect={(source) => select("terminal", source)}
      >
        <NeedsOperatorBadge count={needsOperatorCount} />
      </SwitchButton>
      <SwitchButton
        id="settings"
        label="Settings"
        description="Settings (Ctrl+,)"
        icon={Settings}
        isCurrent={isSettings}
        // Already there: stay on the open panel instead of going to the first.
        onSelect={(source) => {
          if (!isSettings) select("settings", source);
        }}
      />
      {/* The mode switch lives in this menu, so it keeps the button alive even
          when the current mode lists no page of its own. */}
      {(moreGroups.length > 0 || canSwitchMode) && (
        <MoreMenu
          groups={moreGroups}
          activeTab={activeTab}
          onSelectId={select}
          productMode={productMode}
          onProductModeChange={onProductModeChange}
          canSwitchMode={canSwitchMode}
        />
      )}
    </nav>
  );
}

export type NavigationSwitchProps = Pick<
  NavigationSwitchViewProps,
  "activeTab" | "onTabChange" | "needsOperatorCount"
>;

export function NavigationSwitch(props: NavigationSwitchProps) {
  const { activeTab } = props;
  const { mode, setMode, canSwitchMode } = useProductMode();
  const { isEnabled } = useFeatureDisclosure();
  const advanced = isEnabled("advanced");
  const moreGroups = useMemo(
    () => buildMoreGroups({ advanced, productMode: mode }, activeTab),
    [advanced, mode, activeTab],
  );

  return (
    <NavigationSwitchView
      {...props}
      moreGroups={moreGroups}
      productMode={mode}
      onProductModeChange={setMode}
      canSwitchMode={canSwitchMode}
    />
  );
}
