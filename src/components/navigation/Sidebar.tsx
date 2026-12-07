/**
 * Sidebar.tsx
 *
 * Two-level sidebar navigation for the qontinui-runner application.
 * Uses the shared @qontinui/navigation package for navigation structure and state management.
 *
 * Features:
 * - Main sidebar with collapsible groups
 * - Secondary flyout sidebar that slides out for items with children
 * - Matches the qontinui-web navigation pattern
 * - Persistent expanded/collapsed state in instanceStorage
 * - Keyboard navigation support
 * - Tooltips on hover when collapsed
 * - Workflow Queue for sequencing workflows
 */

import {
  useEffect,
  useState,
  useCallback,
  useRef,
  useReducer,
  useMemo,
  KeyboardEvent,
} from "react";
import { instanceStorage } from "@/lib/instance-storage";
import { resolveExternalTabId, type MainTabId } from "@/components/app/tab-types";
import {
  Play,
  Bot,
  ScrollText,
  BookOpen,
  BookText,
  Bug,
  Camera,
  Calendar,
  CheckCircle2,
  Settings,
  HelpCircle,
  ChevronDown,
  ChevronRight,
  PanelLeftClose,
  PanelLeft,
  Eye,
  LucideIcon,
  Sparkles,
  TestTube,
  Activity,
  History,
  MousePointer2,
  Layers,
  LayoutDashboard,
  ClipboardCheck,
  Zap,
  Radio,
  Radar,
  Image,
  ClipboardList,
  FileText,
  FileSearch,
  BarChart3,
  Cloud,
  FolderOpen,
  Tag,
  Database,
  User,
  HardDrive,
  Wrench,
  Download,
  Archive,
  FlaskConical,
  Globe,
  Code,
  Puzzle,
  ShieldCheck,
  GitBranch,
  Monitor,
  Palette,
  Bell,
  Key,
  CreditCard,
  ShieldAlert,
  X,
  Accessibility,
  Brain,
  Webhook,
  Wifi,
  Terminal,
  AlertCircle,
  ListChecks,
  RotateCcw,
  MessageSquare,
  Server,
  Workflow,
  Cpu,
  Plug,
  Network,
  Repeat,
  Video,
  Target,
  Package,
} from "lucide-react";

// Import shared navigation structure and state management
import {
  type NavigationItem as SharedNavigationItem,
  type NavigationGroup as SharedNavigationGroup,
  type IconName,
  getRunnerNavigation,
  getChildrenForPlatform,
  getChildrenItems,
  findItemById,
  getItemGroup,
  getProductMode,
  getShowHiddenItems,
  isItemAvailable,
  NAVIGATION_GROUPS,
  setProductMode,
  setShowHiddenItems,
  STORAGE_KEYS,
  createInitialState,
  navigationReducer,
  navigationActions,
  isGroupExpanded,
  serializeState,
  deserializeState,
  useNavigationItem,
} from "@qontinui/navigation";
import { useProductMode, type ProductMode } from "@/contexts/ProductModeContext";
import { useFeatureDisclosure, type FeatureDisclosure } from "@/contexts/FeatureDisclosureContext";
import { isSettingsNavItemVisible } from "@/components/settings/settings-tabs";
import { useSupervisorObserved } from "@/hooks/useSupervisorObservation";

// ============================================================================
// Icon Mapping
// ============================================================================

const ICON_MAP: Record<IconName, LucideIcon> = {
  Play,
  Activity,
  History,
  Bot,
  Bug,
  Settings,
  HelpCircle,
  ChevronDown,
  ChevronRight,
  ScrollText,
  LayoutDashboard,
  ClipboardCheck,
  Zap,
  Radio,
  Radar,
  Image,
  ClipboardList,
  FileText,
  FileSearch,
  TestTube,
  BarChart3,
  Database,
  Cloud,
  BookOpen,
  BookText,
  CheckCircle2,
  Sparkles,
  MousePointer2,
  Layers,
  FlaskConical,
  Camera,
  GitBranch,
  Globe,
  Code,
  Puzzle,
  ShieldCheck,
  FolderOpen,
  Tag,
  Plug,
  Calendar,
  User,
  HardDrive,
  Wrench,
  Download,
  Archive,
  Monitor,
  Palette,
  Bell,
  Key,
  CreditCard,
  ShieldAlert,
  Accessibility,
  Brain,
  Eye,
  Webhook,
  Wifi,
  Terminal,
  AlertCircle,
  ListChecks,
  RotateCcw,
  MessageSquare,
  Server,
  Workflow,
  Cpu,
  Network,
  Repeat,
  Video,
  Target,
  Package,
};

function getIconComponent(iconName: IconName): LucideIcon {
  return ICON_MAP[iconName] || HelpCircle;
}

// ============================================================================
// Types
// ============================================================================

export interface SidebarProps {
  activeTab: string;
  /**
   * Dispatches a tab change. Typed to `MainTabId` — NOT `string` — on purpose:
   * this is the nav->tab boundary, and it is the one place a bogus id (like the
   * old `"memory"`, which was in no `MainTabId` union member) could leak into
   * `TabContent` and render a blank page. Callers must not cast; Sidebar itself
   * validates every raw nav-package id through `selectTab` before dispatching.
   */
  onTabChange: (tab: MainTabId) => void;
  collapsed: boolean;
  onCollapsedChange: (collapsed: boolean) => void;
}

export interface ResolvedNavigationItem {
  id: string;
  label: string;
  icon: LucideIcon;
  description?: string;
  hasChildren?: boolean;
  selectsFirstChild?: boolean;
  /**
   * Parent item that ALSO has a page of its own (e.g. Runs -> the run browser).
   * Distinct from `selectsFirstChild`: that activates `children[0].id`
   * (`"run-recap"`), this activates the parent's OWN id (`"runs"`).
   */
  hasOwnPage?: boolean;
  badge?: { type: string; value?: string | number; variant?: string };
  hiddenInProd?: boolean; // For showing "dev" badge on items hidden in production
}

interface ResolvedNavigationGroup {
  id: string;
  label: string;
  items: ResolvedNavigationItem[];
  defaultExpanded?: boolean;
}

// ============================================================================
// Navigation Data Transformation
// ============================================================================

function transformItem(item: SharedNavigationItem): ResolvedNavigationItem {
  return {
    id: item.id,
    label: item.label,
    icon: getIconComponent(item.icon),
    description: item.description,
    hasChildren: item.hasChildren,
    selectsFirstChild: item.selectsFirstChild,
    hasOwnPage: item.hasOwnPage,
    hiddenInProd: item.hiddenInProd,
  };
}

function transformGroup(group: SharedNavigationGroup): ResolvedNavigationGroup {
  return {
    id: group.id,
    label: group.label,
    items: group.items.map(transformItem),
    defaultExpanded: group.defaultExpanded,
  };
}

/**
 * Children of a parent nav item (the flyout contents), already filtered for the
 * runner platform by the shared package.
 *
 * `isDisclosureEnabled` additionally drops the settings panels whose feature
 * disclosure is off, so the Settings flyout lists exactly what the Settings
 * page's own sub-nav lists. Without it the two disagree: the flyout would offer
 * "Playwright", and clicking it would open a Settings page whose sub-nav has no
 * such button. The requirement itself lives in `settings-tabs.ts` — see
 * `isSettingsNavItemVisible` for why it is not on the nav package's items.
 *
 * `activeTab` is threaded in for the SAME reason the Settings sub-nav takes it:
 * the rule is "visible UNION active". A gated panel that is currently open must
 * keep its entry here too, or the flyout hides the very page on screen and the
 * user cannot navigate back to it.
 */
function getChildItems(
  parentId: string,
  isDisclosureEnabled: (disclosure: FeatureDisclosure) => boolean,
  activeTab: string,
  supervisorObserved: boolean,
): ResolvedNavigationItem[] {
  const visible = getChildrenForPlatform(parentId, "runner").filter((child) =>
    isSettingsNavItemVisible(child.id, isDisclosureEnabled, activeTab, supervisorObserved),
  );
  if (visible.some((child) => child.id === activeTab)) return visible.map(transformItem);

  // The active child is currently demoted (a gated settings panel, or a
  // loop-only Runs tab like Image Recognition). Restore it — in its canonical
  // position, not appended — so the flyout still lists the page on screen.
  const all = getChildrenItems(parentId);
  if (!all.some((child) => child.id === activeTab)) return visible.map(transformItem);
  const visibleIds = new Set(visible.map((child) => child.id));
  return all
    .filter((child) => visibleIds.has(child.id) || child.id === activeTab)
    .map(transformItem);
}

/**
 * The sidebar's groups, with the SAME "visible UNION active" rule the flyout and
 * the Settings sub-nav apply.
 *
 * Without the union term, navigating to a demoted page — a UI Bridge
 * `activate-tab prompt-home`, a deep-link, or simply turning a disclosure off
 * while sitting on one of its pages — renders that page with nothing marked
 * active in the sidebar and no entry to return to. The page is reachable but
 * invisible, which is indistinguishable from a broken nav.
 *
 * Restoring is deliberately a LIVE-only behaviour: `resolveLandingTab` bounces a
 * demoted tab at cold start instead, because nobody asked to open there.
 */
function buildNavigationGroups(activeTab: string): ResolvedNavigationGroup[] {
  const groups = getRunnerNavigation().map(transformGroup);
  const shownAtTopLevel = groups.some((group) => group.items.some((item) => item.id === activeTab));
  if (shownAtTopLevel) return groups;

  const activeItem = findItemById(activeTab);
  const homeGroup = getItemGroup(activeTab);
  // Not a top-level nav item (a flyout child, or a page with no sidebar entry
  // at all) — nothing to restore here.
  if (!activeItem || !homeGroup || !homeGroup.items.some((i) => i.id === activeTab)) {
    return groups;
  }

  // The union rule covers the DISCLOSURES only. `hiddenInProd` and `platforms`
  // are different statements: "must not exist in a production build" and "is
  // not this app's page" — neither is something the user can opt into, so
  // neither may be unioned in. Without this check, driving a production runner
  // to `event-history` (dev-only AND advanced, and the sole CONFIGURE item)
  // would revive a whole dev-only group into the production sidebar.
  //
  // Re-runs the registry's own gate with the disclosure filters forced OPEN, so
  // exactly the two dimensions we mean to bypass are bypassed.
  const prevShowHidden = getShowHiddenItems();
  const prevMode = getProductMode();
  let allowedIgnoringDisclosures: boolean;
  try {
    setShowHiddenItems(true);
    setProductMode(null);
    allowedIgnoringDisclosures = isItemAvailable(activeItem, "runner");
  } finally {
    setShowHiddenItems(prevShowHidden);
    setProductMode(prevMode);
  }
  if (!allowedIgnoringDisclosures) return groups;

  const restored = transformItem(activeItem);
  const existing = groups.find((group) => group.id === homeGroup.id);
  if (existing) {
    // Canonical position within the group.
    const order = homeGroup.items.map((i) => i.id);
    const items = [...existing.items, restored].sort(
      (a, b) => order.indexOf(a.id) - order.indexOf(b.id),
    );
    return groups.map((group) => (group.id === existing.id ? { ...group, items } : group));
  }

  // The whole group was dropped (every item demoted). Re-add it carrying only
  // the active item, in its canonical position among the groups.
  const groupOrder = NAVIGATION_GROUPS.map((g) => g.id);
  const revived: ResolvedNavigationGroup = {
    id: homeGroup.id,
    label: homeGroup.label,
    items: [restored],
    defaultExpanded: true,
  };
  const next = [...groups, revived];
  next.sort((a, b) => groupOrder.indexOf(a.id) - groupOrder.indexOf(b.id));
  return next;
}

// ============================================================================
// Constants
// ============================================================================

const SIDEBAR_WIDTH_EXPANDED = 200;
const SIDEBAR_WIDTH_COLLAPSED = 56;
const FLYOUT_WIDTH = 260;

// ============================================================================
// Tooltip Component
// ============================================================================

interface TooltipProps {
  content: string;
  children: React.ReactNode;
  disabled?: boolean;
}

function Tooltip({ content, children, disabled }: TooltipProps) {
  const [visible, setVisible] = useState(false);
  const [position, setPosition] = useState({ top: 0, left: 0 });
  const triggerRef = useRef<HTMLDivElement>(null);
  const timeoutRef = useRef<number | null>(null);

  const showTooltip = useCallback(() => {
    if (disabled) return;
    timeoutRef.current = window.setTimeout(() => {
      if (triggerRef.current) {
        const rect = triggerRef.current.getBoundingClientRect();
        setPosition({ top: rect.top + rect.height / 2, left: rect.right + 8 });
      }
      setVisible(true);
    }, 200);
  }, [disabled]);

  const hideTooltip = useCallback(() => {
    if (timeoutRef.current) {
      clearTimeout(timeoutRef.current);
      timeoutRef.current = null;
    }
    setVisible(false);
  }, []);

  useEffect(() => {
    return () => {
      if (timeoutRef.current) {
        clearTimeout(timeoutRef.current);
      }
    };
  }, []);

  return (
    <div
      ref={triggerRef}
      onMouseEnter={showTooltip}
      onMouseLeave={hideTooltip}
      onFocus={showTooltip}
      onBlur={hideTooltip}
      className="relative"
    >
      {children}
      {visible && !disabled && (
        <div
          className="fixed z-50 px-2 py-1 text-sm bg-popover text-popover-foreground
                     border border-border rounded-md shadow-lg whitespace-nowrap
                     animate-in fade-in-0 zoom-in-95 duration-100"
          style={{
            left: position.left,
            top: position.top,
            transform: "translateY(-50%)",
          }}
        >
          {content}
        </div>
      )}
    </div>
  );
}

// ============================================================================
// Navigation Item Component
// ============================================================================

interface NavItemProps {
  item: ResolvedNavigationItem;
  isActive: boolean;
  isParentActive?: boolean;
  collapsed: boolean;
  onClick: () => void;
  onKeyDown: (e: KeyboardEvent) => void;
  tabIndex: number;
  dataNavItem: string;
}

// Exported for `Sidebar.uiBridgeId.test.tsx`, which renders it through
// `react-dom/server` (the runner's vitest config is `environment: "node"`).
export function NavItem({
  item,
  isActive,
  isParentActive,
  collapsed,
  onClick,
  onKeyDown,
  tabIndex,
  dataNavItem,
}: NavItemProps) {
  const Icon = item.icon;
  const showActiveState = isActive || isParentActive;

  // Register this item with the UI Bridge as `nav:<item.id>` so
  // discovery/control endpoints can see every sidebar entry regardless of
  // group collapse state or scroll position. Clicking the bridge-registered
  // element triggers the same handler the user's click would.
  useNavigationItem(item, onClick);

  const button = (
    <button
      data-nav-item={dataNavItem}
      // Author-controlled, position-independent control id.
      //
      // Without this stamp `AutoRegisterProvider` (mounted in `App.tsx` with
      // `idStrategy="prefer-existing"`) derives one via `generateSemanticId`,
      // which bakes `getSiblingIndex(element)` — a POSITIONAL index over the
      // parent's same-tag children — into the base id. Adding, removing or
      // hiding any nav sibling then shifts every id after it, so the same
      // button alternated between `button-projects` and `button-projects-0`
      // across re-renders and two different buttons could both end in `-0`.
      // Recorded automation scripts were unreplayable and every multi-step
      // navigation needed a fresh `/control/discover` between clicks.
      //
      // `nav:<item.id>` is not a new vocabulary: `useNavigationItem` (called
      // just above) ALREADY registers this item under exactly that id. The id
      // was simply never stamped onto the DOM node, so the auto-registrar
      // minted a second, drifting one alongside it. Stamping it here makes the
      // node take the SDK's `existingStamp` branch in `useAutoRegister`, which
      // bypasses both `getSiblingIndex` and the collision-suffix loop and never
      // overwrites an author-supplied id. One id vocabulary per control.
      data-ui-bridge-id={`nav:${item.id}`}
      // Keep this nav item in the UI Bridge registry for the whole time
      // it's mounted, even when the enclosing NavGroup is collapsed
      // (opacity:0 / max-height:0) or the sidebar scroll container hides
      // it below the fold. Without this, `/control/discover` returns
      // only the nav items currently on-screen, so agent-driven testing
      // can't reach tabs under collapsed groups (Settings, BUILD,
      // CONFIGURE, SCHEDULE). Consumed by useAutoRegister via its
      // UI_BRIDGE_PERSIST_ATTR opt-in.
      data-ui-bridge-persist="true"
      onClick={onClick}
      onKeyDown={onKeyDown}
      tabIndex={tabIndex}
      className={`
        w-full flex items-center gap-3 py-2 rounded-md text-sm font-medium
        transition-all duration-200 outline-hidden
        focus-visible:ring-2 focus-visible:ring-primary focus-visible:ring-offset-2
        focus-visible:ring-offset-background
        px-3
        ${
          showActiveState
            ? "bg-primary/15 text-primary border-l-2 border-primary ml-[-1px]"
            : "text-muted-foreground hover:text-foreground hover:bg-muted/30"
        }
        ${collapsed ? "justify-center px-0" : ""}
      `}
      aria-current={isActive ? "page" : undefined}
      aria-label={item.label}
    >
      <Icon className={`w-4 h-4 shrink-0 ${showActiveState ? "text-primary" : ""}`} />
      {!collapsed && (
        <>
          <span className="truncate flex-1 text-left">{item.label}</span>
          {item.hiddenInProd && (
            <span className="text-[9px] font-bold uppercase px-1 py-0.5 rounded bg-gray-500/20 text-gray-400 border border-gray-500/30">
              dev
            </span>
          )}
          {item.hasChildren && <ChevronRight className="w-3 h-3 opacity-50" />}
        </>
      )}
    </button>
  );

  if (collapsed) {
    return <Tooltip content={item.label}>{button}</Tooltip>;
  }

  return button;
}

// ============================================================================
// Flyout Item Component (for secondary sidebar)
// ============================================================================

interface FlyoutItemProps {
  item: ResolvedNavigationItem;
  isActive: boolean;
  onClick: () => void;
  index: number;
}

export function FlyoutItem({ item, isActive, onClick, index }: FlyoutItemProps) {
  const Icon = item.icon;

  // Flyout items are secondary-nav children — same treatment as NavItem so
  // bridge clients can reach them via `nav:<id>`.
  useNavigationItem(item, onClick);

  return (
    <button
      onClick={onClick}
      // Same author-controlled id as `NavItem` — see the long comment there.
      // `useNavigationItem` above already publishes this item as
      // `nav:<item.id>`; stamping it keeps `AutoRegisterProvider` from minting
      // a second, sibling-index-derived id for the same control.
      data-ui-bridge-id={`nav:${item.id}`}
      // Flyout items render inside a sidebar secondary panel that animates
      // in/out. Same rationale as NavItem: keep them discoverable by UI
      // Bridge clients regardless of animation/visibility state.
      data-ui-bridge-persist="true"
      className={`
        w-full p-3 rounded-lg flex items-start gap-3 transition-all duration-200 text-left group
        animate-in fade-in slide-in-from-left-2
        ${isActive ? "bg-primary/10" : "hover:bg-muted/30"}
      `}
      style={{
        animationDelay: `${index * 30}ms`,
        animationFillMode: "backwards",
      }}
      aria-current={isActive ? "page" : undefined}
      aria-label={item.label}
    >
      {/* Icon */}
      <div
        className={`
          shrink-0 p-2 rounded-lg transition-all duration-200
          ${isActive ? "bg-primary/15" : "bg-muted/30 group-hover:bg-muted/50"}
        `}
      >
        <Icon
          className={`w-4 h-4 ${isActive ? "text-primary" : "text-muted-foreground group-hover:text-foreground"}`}
        />
      </div>

      {/* Content */}
      <div className="flex-1 min-w-0 pt-0.5">
        <div className="flex items-center gap-2">
          <span
            className={`
              font-medium truncate
              ${isActive ? "text-primary" : "text-muted-foreground group-hover:text-foreground"}
            `}
          >
            {item.label}
          </span>
          {item.hiddenInProd && (
            <span className="text-[9px] font-bold uppercase px-1 py-0.5 rounded bg-gray-500/20 text-gray-400 border border-gray-500/30">
              dev
            </span>
          )}
        </div>
        {item.description && (
          <p className="text-xs text-muted-foreground/70 mt-0.5 line-clamp-2">{item.description}</p>
        )}
      </div>

      {/* Active indicator */}
      {isActive && <div className="shrink-0 w-1.5 h-1.5 rounded-full bg-primary mt-2" />}
    </button>
  );
}

// ============================================================================
// Navigation Group Component
// ============================================================================

interface NavGroupProps {
  group: ResolvedNavigationGroup;
  isExpanded: boolean;
  onToggle: () => void;
  activeTab: string;
  onItemClick: (item: ResolvedNavigationItem) => void;
  collapsed: boolean;
  onKeyDown: (e: KeyboardEvent, itemId: string) => void;
  getTabIndex: (itemId: string) => number;
  openFlyoutId: string | null;
  /** Disclosure predicate, threaded through so child lookups match the sidebar. */
  isDisclosureEnabled: (disclosure: FeatureDisclosure) => boolean;
  /** Dev-surface settings entries are listed only when a supervisor is observed. */
  supervisorObserved: boolean;
}

function NavGroup({
  group,
  isExpanded,
  onToggle,
  activeTab,
  onItemClick,
  collapsed,
  onKeyDown,
  getTabIndex,
  openFlyoutId,
  isDisclosureEnabled,
  supervisorObserved,
}: NavGroupProps) {
  const ChevronIcon = isExpanded ? ChevronDown : ChevronRight;

  if (collapsed) {
    return (
      <div className="space-y-1">
        {group.items.map((item) => {
          const isParentActive =
            item.hasChildren &&
            getChildItems(item.id, isDisclosureEnabled, activeTab, supervisorObserved).some(
              (child) => child.id === activeTab,
            );

          return (
            <NavItem
              key={item.id}
              item={item}
              isActive={activeTab === item.id}
              isParentActive={isParentActive}
              collapsed={collapsed}
              onClick={() => onItemClick(item)}
              onKeyDown={(e) => onKeyDown(e, item.id)}
              tabIndex={getTabIndex(item.id)}
              dataNavItem={item.id}
            />
          );
        })}
      </div>
    );
  }

  // Ungrouped items: render without a collapsible header
  if (!group.label) {
    return (
      <div className="space-y-0.5">
        {group.items.map((item) => {
          const isParentActive =
            item.hasChildren &&
            getChildItems(item.id, isDisclosureEnabled, activeTab, supervisorObserved).some(
              (child) => child.id === activeTab,
            );
          const isFlyoutOpen = openFlyoutId === item.id;

          return (
            <NavItem
              key={item.id}
              item={item}
              isActive={activeTab === item.id}
              isParentActive={isParentActive || isFlyoutOpen}
              collapsed={collapsed}
              onClick={() => onItemClick(item)}
              onKeyDown={(e) => onKeyDown(e, item.id)}
              tabIndex={getTabIndex(item.id)}
              dataNavItem={item.id}
            />
          );
        })}
      </div>
    );
  }

  return (
    <div className="space-y-1">
      <button
        onClick={onToggle}
        // Group-header toggles (BUILD, CONFIGURE, SCHEDULE, SYSTEM) live in
        // the scrollable sidebar container. Same persist rationale as the
        // leaf NavItems — clients need to be able to expand a collapsed
        // group via the bridge even when it's scrolled off-screen.
        data-ui-bridge-persist="true"
        className="w-full flex items-center justify-between px-2 py-1.5 text-xs
                   font-semibold text-muted-foreground/70 hover:text-muted-foreground
                   transition-colors uppercase tracking-wider outline-hidden
                   focus-visible:ring-2 focus-visible:ring-primary focus-visible:ring-inset"
        aria-expanded={isExpanded}
      >
        <span>{group.label}</span>
        <ChevronIcon className="w-3 h-3" />
      </button>

      <div
        className={`
          space-y-0.5 overflow-hidden transition-all duration-200
          ${isExpanded ? "opacity-100 max-h-[600px]" : "opacity-0 max-h-0"}
        `}
      >
        {group.items.map((item) => {
          const isParentActive =
            item.hasChildren &&
            getChildItems(item.id, isDisclosureEnabled, activeTab, supervisorObserved).some(
              (child) => child.id === activeTab,
            );
          const isFlyoutOpen = openFlyoutId === item.id;

          return (
            <NavItem
              key={item.id}
              item={item}
              isActive={activeTab === item.id}
              isParentActive={isParentActive || isFlyoutOpen}
              collapsed={collapsed}
              onClick={() => onItemClick(item)}
              onKeyDown={(e) => onKeyDown(e, item.id)}
              tabIndex={getTabIndex(item.id)}
              dataNavItem={item.id}
            />
          );
        })}
      </div>
    </div>
  );
}

// ============================================================================
// Flyout Sidebar Component
// ============================================================================

interface FlyoutSidebarProps {
  isOpen: boolean;
  parentId: string | null;
  parentLabel: string;
  items: ResolvedNavigationItem[];
  activeTab: string;
  onTabChange: (tab: string) => void;
  onClose: () => void;
}

function FlyoutSidebar({
  isOpen,
  parentLabel,
  items,
  activeTab,
  onTabChange,
  onClose,
}: FlyoutSidebarProps) {
  const flyoutRef = useRef<HTMLDivElement>(null);

  // Handle click outside to close
  useEffect(() => {
    const handleClickOutside = (event: MouseEvent) => {
      if (flyoutRef.current && !flyoutRef.current.contains(event.target as Node)) {
        const sidebar = document.querySelector('[data-sidebar="true"]');
        if (sidebar && sidebar.contains(event.target as Node)) {
          return;
        }
        onClose();
      }
    };

    const handleEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        onClose();
      }
    };

    if (isOpen) {
      document.addEventListener("mousedown", handleClickOutside);
      document.addEventListener("keydown", handleEscape as unknown as EventListener);
    }

    return () => {
      document.removeEventListener("mousedown", handleClickOutside);
      document.removeEventListener("keydown", handleEscape as unknown as EventListener);
    };
  }, [isOpen, onClose]);

  // `invisible` (visibility: hidden) on the closed state is load-bearing — it
  // is not a second way of saying `opacity-0`.
  //
  // The closed flyout is an in-flow flex sibling of the sidebar with
  // `width: 0`. Its CHILDREN are still laid out: the header's `px-4` plus
  // `justify-between` pushes the close button out past the zero-width box,
  // where it lands at roughly x 232-260, y 46-65 — on top of the terminal page
  // tab strip, which starts at the same x precisely because the closed flyout
  // contributes no width. `overflow-hidden` clips the PAINTING, so a human sees
  // nothing, but it does not move the box: `getBoundingClientRect` still
  // reports the overlap, and the layout analyzer measured 532 px² of it between
  // `button-close-flyout` and `tab-switch-to-terminal` on `/terminal`.
  //
  // Painting was never the whole problem. `opacity-0 pointer-events-none`
  // leaves the subtree in the accessibility tree and in TAB ORDER, so a
  // keyboard user tabbing across the Terminal page landed on an invisible
  // "Close flyout" button — and the UI Bridge's auto-register scanner
  // registered it as a live element: the visibility test in the pinned
  // ui-bridge (0.65) reads only the element's OWN computed style and
  // `opacity` does not inherit. Releases that carry the ancestor-opacity gate
  // also refuse a control under an `opacity:0` ancestor on its paint-parent
  // chain (`data-ui-bridge-persist="true"` bypasses that).
  //
  // `visibility` does inherit, so hiding the container hides the whole subtree
  // for hit-testing, focus order, the a11y tree and that scanner at once. It is
  // also animatable as a discrete property whose interpolation holds the box
  // `visible` for the duration of any transition ending at `visible`, so the
  // 300 ms width/opacity animation still plays in both directions.
  // `pointer-events-none` is kept: it costs nothing and states the same intent
  // to anything reading only that property.
  return (
    <div
      ref={flyoutRef}
      className={`
        h-full flex flex-col bg-card border-r border-border/50
        transition-all duration-300 ease-in-out overflow-hidden
        ${isOpen ? "opacity-100 visible" : "opacity-0 invisible pointer-events-none"}
      `}
      style={{ width: isOpen ? FLYOUT_WIDTH : 0 }}
    >
      {/* Header */}
      <div className="h-12 border-b border-border/50 flex items-center justify-between px-4 bg-gradient-to-r from-primary/5 to-transparent">
        <div className="flex items-center gap-3">
          <div className="w-1 h-6 rounded-full bg-primary" />
          <h2 className="text-sm font-semibold text-foreground">{parentLabel}</h2>
        </div>
        <button
          onClick={onClose}
          className="p-1.5 rounded-md text-muted-foreground hover:text-foreground
                     hover:bg-muted/50 transition-colors"
          aria-label="Close flyout"
        >
          <X className="w-4 h-4" />
        </button>
      </div>

      {/* Items */}
      <div className="flex-1 overflow-y-auto p-3 space-y-1">
        {items.map((item, index) => (
          <FlyoutItem
            key={item.id}
            item={item}
            isActive={activeTab === item.id}
            onClick={() => {
              onTabChange(item.id);
              onClose();
            }}
            index={index}
          />
        ))}
      </div>

      {/* Bottom gradient */}
      <div className="absolute bottom-0 left-0 right-0 h-16 pointer-events-none bg-gradient-to-t from-primary/5 to-transparent" />
    </div>
  );
}

// ============================================================================
// Product Mode Switcher Component
// ============================================================================

interface ProductModeSwitcherProps {
  mode: ProductMode;
  onModeChange: (mode: ProductMode) => void;
  collapsed: boolean;
}

function ProductModeSwitcher({ mode, onModeChange, collapsed }: ProductModeSwitcherProps) {
  if (collapsed) {
    return (
      <Tooltip content={mode === "ai" ? "Switch to Visual" : "Switch to AI Dev"}>
        <button
          onClick={() => onModeChange(mode === "ai" ? "visual" : "ai")}
          aria-label={mode === "ai" ? "Switch to Visual mode" : "Switch to AI Dev mode"}
          className="w-full flex items-center justify-center py-2 rounded-md
                     hover:bg-muted/30 transition-colors"
        >
          {mode === "ai" ? (
            <Bot className="w-4 h-4 text-primary" />
          ) : (
            <Eye className="w-4 h-4 text-cyan-400" />
          )}
        </button>
      </Tooltip>
    );
  }

  return (
    <div
      className="flex items-center gap-0.5 p-0.5 rounded-md bg-muted/20 border border-border/50"
      role="group"
      aria-label="Product mode"
    >
      <button
        onClick={() => onModeChange("ai")}
        aria-pressed={mode === "ai"}
        className={`
          flex-1 flex items-center justify-center gap-1.5 px-2 py-1 rounded text-xs font-medium
          transition-all duration-150
          ${
            mode === "ai"
              ? "bg-card text-foreground shadow-xs"
              : "text-muted-foreground hover:text-foreground"
          }
        `}
      >
        <Bot className="w-3.5 h-3.5" />
        AI Dev
      </button>
      <button
        onClick={() => onModeChange("visual")}
        aria-pressed={mode === "visual"}
        className={`
          flex-1 flex items-center justify-center gap-1.5 px-2 py-1 rounded text-xs font-medium
          transition-all duration-150
          ${
            mode === "visual"
              ? "bg-card text-foreground shadow-xs"
              : "text-muted-foreground hover:text-foreground"
          }
        `}
      >
        <Eye className="w-3.5 h-3.5" />
        Visual
      </button>
    </div>
  );
}

// ============================================================================
// Sidebar Component
// ============================================================================

export function Sidebar({ activeTab, onTabChange, collapsed, onCollapsedChange }: SidebarProps) {
  // Use shared navigation state management
  const [navState, dispatch] = useReducer(navigationReducer, undefined, () => {
    try {
      const stored = instanceStorage.getItem(STORAGE_KEYS.state);
      if (stored) {
        const parsed = deserializeState(stored);
        if (parsed) {
          return {
            activeItemId: activeTab,
            expandedGroups: parsed.expandedGroups ?? new Set(["run", "system"]),
            expandedItems: parsed.expandedItems ?? new Set(),
            secondarySidebar: { isOpen: false, parentId: null, items: [] },
            isCollapsed: collapsed,
          };
        }
      }
    } catch {
      // Ignore
    }
    return createInitialState({
      activeItemId: activeTab,
      isCollapsed: collapsed,
    });
  });

  // Product mode filtering. `productMode` is already pinned to "ai" by
  // ProductModeContext while the "visual" disclosure is off, and
  // `canSwitchMode` says whether the AI Dev / Visual switcher is offered at all.
  const { mode: productMode, setMode: setProductModeState, canSwitchMode } = useProductMode();

  // "Show advanced automation features" — reveals the loop-workflow and
  // workflow-authoring nav items flagged `hidden` for the runner platform in
  // @qontinui/navigation when enabled.
  const { isEnabled } = useFeatureDisclosure();
  const showAdvancedAutomation = isEnabled("advanced");
  // Dev-only settings entries (Test My Change, CI Runner) need an OBSERVED
  // supervisor — the same shared read the panels gate on.
  const supervisorObserved = useSupervisorObserved();

  // Sync product mode + hidden-item visibility to shared navigation package and
  // rebuild groups. Both must run before buildNavigationGroups() so the freshly
  // built groups reflect the current toggle states.
  const navigationGroups = useMemo(() => {
    setProductMode(productMode);
    setShowHiddenItems(showAdvancedAutomation);
    return buildNavigationGroups(activeTab);
  }, [productMode, showAdvancedAutomation, activeTab]);

  // Flyout state
  const [openFlyout, setOpenFlyout] = useState<{
    id: string;
    label: string;
    items: ResolvedNavigationItem[];
  } | null>(null);

  const [focusedItemId, setFocusedItemId] = useState<string | null>(null);

  // Keep a ref to navState so effects can read it without depending on it
  const navStateRef = useRef(navState);
  useEffect(() => {
    navStateRef.current = navState;
  }, [navState]);

  // Persist state changes
  useEffect(() => {
    instanceStorage.setItem(STORAGE_KEYS.state, serializeState(navState));
  }, [navState]);

  // Auto-expand the group containing the active tab (accordion-aware).
  // Uses navStateRef to read current state without creating a dependency cycle
  // (this effect dispatches actions that update navState).
  useEffect(() => {
    if (collapsed) return;
    const currentState = navStateRef.current;
    const activeGroup = navigationGroups.find((g) =>
      g.items.some(
        (item) =>
          item.id === activeTab ||
          (item.hasChildren &&
            getChildItems(item.id, isEnabled, activeTab, supervisorObserved).some(
              (child) => child.id === activeTab,
            )),
      ),
    );
    if (activeGroup && !isGroupExpanded(currentState, activeGroup.id)) {
      // Collapse all other groups, then expand the active one
      navigationGroups.forEach((g) => {
        if (g.id !== activeGroup.id && isGroupExpanded(currentState, g.id)) {
          dispatch(navigationActions.collapseGroup(g.id));
        }
      });
      dispatch(navigationActions.expandGroup(activeGroup.id));
    }
  }, [activeTab, collapsed, navigationGroups, isEnabled, supervisorObserved]);

  const toggleGroup = useCallback(
    (groupId: string) => {
      const isCurrentlyExpanded = isGroupExpanded(navState, groupId);

      if (!isCurrentlyExpanded) {
        // Accordion: collapse all other groups before expanding this one
        navigationGroups.forEach((g) => {
          if (g.id !== groupId && isGroupExpanded(navState, g.id)) {
            dispatch(navigationActions.collapseGroup(g.id));
          }
        });
      }

      dispatch(navigationActions.toggleGroup(groupId));
    },
    [navState, navigationGroups],
  );

  const openFlyoutSidebar = useCallback(
    (item: ResolvedNavigationItem) => {
      const children = getChildItems(item.id, isEnabled, activeTab, supervisorObserved);
      setOpenFlyout({
        id: item.id,
        label: item.label,
        items: children,
      });
    },
    [isEnabled, activeTab, supervisorObserved],
  );

  const closeFlyout = useCallback(() => {
    setOpenFlyout(null);
  }, []);

  /**
   * The nav -> tab boundary. Navigation item ids arrive from the
   * `@qontinui/navigation` package as plain `string`s; `MainTabId` is a closed
   * union. Every id crosses through here so an id the app cannot render is
   * REJECTED AND LOGGED rather than cast through and silently blanked
   * (the `"memory"` bug: an id in no union member reached `TabContent`, hit its
   * `default: return null`, and rendered an empty page with no diagnostic).
   *
   * Resolution goes through `resolveExternalTabId`, which returns `null` for an
   * unknown id. The earlier version inferred "unknown" from `migrateTabId`
   * returning the fallback tab — a trick that only worked while no real
   * migration targeted the fallback. It stopped being true the moment the
   * landing tab became `terminal` (`run-plan` migrates to exactly that), and it
   * would have started silently swallowing a legitimate legacy click.
   */
  const selectTab = useCallback(
    (rawId: string) => {
      const resolved = resolveExternalTabId(rawId);
      if (!resolved) {
        console.error(
          `[Sidebar] navigation item id "${rawId}" is not a known tab (MainTabId) and has no ` +
            `migration. Ignoring the click instead of navigating to a page that cannot render. ` +
            `Fix the id in @qontinui/navigation or add it to MainTabId + TabContent.`,
        );
        return;
      }
      if (resolved !== rawId) {
        console.warn(
          `[Sidebar] navigation item id "${rawId}" is a legacy alias; migrated to "${resolved}".`,
        );
      }
      onTabChange(resolved);
    },
    [onTabChange],
  );

  const handleItemClick = useCallback(
    (item: ResolvedNavigationItem) => {
      if (item.hasChildren) {
        if (openFlyout?.id === item.id) {
          closeFlyout();
        } else {
          openFlyoutSidebar(item);
          if (item.selectsFirstChild) {
            const children = getChildItems(item.id, isEnabled, activeTab, supervisorObserved);
            if (children.length > 0) {
              selectTab(children[0].id);
            }
          }
        }

        // A parent that also has a page of its own (Runs) activates its OWN id.
        // This is a THIRD case, not a variant of `selectsFirstChild`: that one
        // dispatches `children[0].id` ("run-recap"), which is a different page.
        // Without this branch Runs fell through both arms and dispatched
        // nothing — the item opened its flyout but never navigated.
        if (item.hasOwnPage) {
          selectTab(item.id);
        }
      } else {
        selectTab(item.id);
        closeFlyout();
      }
    },
    [
      openFlyout,
      closeFlyout,
      openFlyoutSidebar,
      selectTab,
      isEnabled,
      activeTab,
      supervisorObserved,
    ],
  );

  const flattenedItems = useMemo(
    () =>
      navigationGroups.flatMap((group) =>
        group.items.map((item) => ({
          ...item,
          groupId: group.id,
        })),
      ),
    [navigationGroups],
  );

  const handleKeyDown = useCallback(
    (e: KeyboardEvent, currentItemId: string) => {
      const currentIndex = flattenedItems.findIndex((item) => item.id === currentItemId);

      switch (e.key) {
        case "ArrowDown": {
          e.preventDefault();
          const nextIndex = Math.min(currentIndex + 1, flattenedItems.length - 1);
          const nextItem = flattenedItems[nextIndex];
          if (nextItem) {
            setFocusedItemId(nextItem.id);
            if (!isGroupExpanded(navState, nextItem.groupId) && !collapsed) {
              dispatch(navigationActions.expandGroup(nextItem.groupId));
            }
          }
          break;
        }
        case "ArrowUp": {
          e.preventDefault();
          const prevIndex = Math.max(currentIndex - 1, 0);
          const prevItem = flattenedItems[prevIndex];
          if (prevItem) {
            setFocusedItemId(prevItem.id);
            if (!isGroupExpanded(navState, prevItem.groupId) && !collapsed) {
              dispatch(navigationActions.expandGroup(prevItem.groupId));
            }
          }
          break;
        }
        case "ArrowRight": {
          e.preventDefault();
          const currentItem = flattenedItems[currentIndex];
          if (currentItem?.hasChildren) {
            openFlyoutSidebar(currentItem);
          }
          break;
        }
        case "ArrowLeft": {
          e.preventDefault();
          if (openFlyout) {
            closeFlyout();
          }
          break;
        }
        case "Enter":
        case " ": {
          e.preventDefault();
          const currentItem = flattenedItems[currentIndex];
          if (currentItem) {
            handleItemClick(currentItem);
          }
          break;
        }
      }
    },
    [
      flattenedItems,
      navState,
      collapsed,
      openFlyout,
      openFlyoutSidebar,
      closeFlyout,
      handleItemClick,
    ],
  );

  useEffect(() => {
    if (focusedItemId) {
      const element = document.querySelector(
        `[data-nav-item="${focusedItemId}"]`,
      ) as HTMLButtonElement;
      element?.focus();
    }
  }, [focusedItemId]);

  const getTabIndex = useCallback(
    (itemId: string) => {
      const firstItem = flattenedItems[0];
      return firstItem?.id === itemId ? 0 : -1;
    },
    [flattenedItems],
  );

  return (
    <div className="flex h-full" data-sidebar="true">
      {/* Main Sidebar */}
      <nav
        data-tutorial-id="sidebar"
        className={`
          h-full flex flex-col bg-card border-r border-border/50
          transition-all duration-300 ease-in-out shrink-0
        `}
        style={{ width: collapsed ? SIDEBAR_WIDTH_COLLAPSED : SIDEBAR_WIDTH_EXPANDED }}
        aria-label="Main navigation"
      >
        {/*
          Product Mode Switcher — rendered ONLY once the user has opted into
          visual GUI automation (Settings → General → "Show visual GUI
          automation"). Visual automation is an optional paradigm alongside the
          Terminal-first default, so its entry point is disclosure-gated the
          same way the advanced/loop-workflow surfaces are, rather than
          permanently occupying the top of every user's sidebar.
        */}
        {canSwitchMode && (
          <div className="px-2 pt-2 pb-0">
            <ProductModeSwitcher
              mode={productMode}
              onModeChange={setProductModeState}
              collapsed={collapsed}
            />
          </div>
        )}

        {/* Navigation Groups */}
        <div className="flex-1 overflow-y-auto py-2 px-2 space-y-4">
          {navigationGroups.map((group) => (
            <NavGroup
              key={group.id}
              group={group}
              isExpanded={collapsed || isGroupExpanded(navState, group.id)}
              onToggle={() => toggleGroup(group.id)}
              activeTab={activeTab}
              onItemClick={handleItemClick}
              collapsed={collapsed}
              onKeyDown={handleKeyDown}
              getTabIndex={getTabIndex}
              openFlyoutId={openFlyout?.id ?? null}
              isDisclosureEnabled={isEnabled}
              supervisorObserved={supervisorObserved}
            />
          ))}
        </div>

        {/* Collapse Toggle Button */}
        <div className="border-t border-border/50 p-2">
          <Tooltip
            content={collapsed ? "Expand sidebar" : "Collapse sidebar"}
            disabled={!collapsed}
          >
            <button
              onClick={() => onCollapsedChange(!collapsed)}
              className={`
                w-full flex items-center gap-3 px-3 py-2 rounded-md text-sm
                text-muted-foreground hover:text-foreground hover:bg-muted/30
                transition-colors outline-hidden
                focus-visible:ring-2 focus-visible:ring-primary focus-visible:ring-offset-2
                focus-visible:ring-offset-background
                ${collapsed ? "justify-center px-0" : ""}
              `}
              aria-label={collapsed ? "Expand sidebar" : "Collapse sidebar"}
            >
              {collapsed ? (
                <PanelLeft className="w-4 h-4" />
              ) : (
                <>
                  <PanelLeftClose className="w-4 h-4" />
                  <span>Collapse</span>
                </>
              )}
            </button>
          </Tooltip>
        </div>
      </nav>

      {/* Flyout Sidebar */}
      <FlyoutSidebar
        isOpen={!!openFlyout}
        parentId={openFlyout?.id ?? null}
        parentLabel={openFlyout?.label ?? ""}
        items={openFlyout?.items ?? []}
        activeTab={activeTab}
        onTabChange={selectTab}
        onClose={closeFlyout}
      />
    </div>
  );
}

// ============================================================================
// Hook for managing sidebar state with instanceStorage persistence
// ============================================================================

export function useSidebarState() {
  const [collapsed, setCollapsed] = useState<boolean>(() => {
    try {
      return instanceStorage.getJSON(STORAGE_KEYS.collapsed, false);
    } catch {
      return false;
    }
  });

  const handleCollapsedChange = useCallback((value: boolean) => {
    setCollapsed(value);
    instanceStorage.setJSON(STORAGE_KEYS.collapsed, value);
  }, []);

  return {
    collapsed,
    onCollapsedChange: handleCollapsedChange,
  };
}

export default Sidebar;
