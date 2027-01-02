import { useCallback, useRef, type ComponentProps, type ReactNode } from "react";

import { NavigationSwitch, type TabChangeSource } from "@/components/navigation";
import StatusIndicator from "@/components/StatusIndicator";
import { AdvisoryStackProvider } from "@/components/terminal/AdvisoryStack";
import { SHOWN_TAB_ATTRIBUTE } from "./active-tab";
import { BannerStack } from "./BannerStack";
import type { MainTabId } from "./tab-types";
import type { useAppNavigation } from "./useAppNavigation";
import { useFocusReturn } from "./useFocusReturn";
import { useSettingsChord } from "./useSettingsChord";

export interface AppShellProps {
  navigation: Pick<
    ReturnType<typeof useAppNavigation>,
    "activeTab" | "setActiveTab" | "isPagePinned" | "needsOperatorCount"
  >;
  /** A full-screen gate covers the app: the keyboard is not the shell's. */
  covered: boolean;
  status: Omit<ComponentProps<typeof StatusIndicator>, "navigation">;
  /** Centred banners, stacked under the status bar. */
  banners?: ReactNode;
  /** A line above the page, full width. */
  notice?: ReactNode;
  /** Top-right advisories that belong to no page. */
  advisories?: ReactNode;
  /** The open page, when it is not the Terminal. */
  page?: ReactNode;
  /** The Terminal surface. Always mounted, so its sessions outlive a visit elsewhere. */
  terminal: ReactNode;
  /** Dialogs and toasts over the page. */
  children?: ReactNode;
}

/**
 * The runner window around its pages: status bar with the navigation switch,
 * banners, the page, and the Terminal, which is hidden rather than unmounted.
 */
export function AppShell({
  navigation,
  covered,
  status,
  banners,
  notice,
  advisories,
  page,
  terminal,
  children,
}: AppShellProps) {
  const { activeTab, setActiveTab, isPagePinned, needsOperatorCount } = navigation;
  const terminalRef = useRef<HTMLDivElement>(null);
  const returnOnShow = useFocusReturn(terminalRef, activeTab === "terminal");

  const changeTab = useCallback(
    (tab: MainTabId, source: TabChangeSource) => {
      if (source === "operator" && tab === "terminal") returnOnShow();
      setActiveTab(tab);
    },
    [returnOnShow, setActiveTab],
  );

  useSettingsChord({ activeTab, onTabChange: changeTab, enabled: !isPagePinned && !covered });

  return (
    <div className="h-screen w-screen bg-background grid-dots flex flex-col overflow-hidden min-w-[1200px] min-h-[700px]">
      <StatusIndicator
        {...status}
        // A window bound to one terminal page has nowhere else to go.
        navigation={
          isPagePinned ? null : (
            <NavigationSwitch
              activeTab={activeTab}
              onTabChange={changeTab}
              needsOperatorCount={needsOperatorCount}
            />
          )
        }
      />
      <BannerStack>{banners}</BannerStack>
      {notice}
      <div className="flex flex-1 overflow-hidden">
        <main {...{ [SHOWN_TAB_ATTRIBUTE]: activeTab }} className="flex-1 overflow-hidden relative">
          {/* The single owner of the top-right advisory corner. */}
          <AdvisoryStackProvider>
            {advisories}
            {page}
            <div
              ref={terminalRef}
              className={`absolute inset-0 flex flex-col ${activeTab === "terminal" ? "" : "hidden"}`}
            >
              {terminal}
            </div>
          </AdvisoryStackProvider>
        </main>
      </div>
      {children}
    </div>
  );
}
