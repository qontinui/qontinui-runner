import { useEffect, useRef } from "react";
import { GLOBAL_CHORDS, matchesChord } from "@/lib/globalChords";
import { isSettingsTabId } from "@/components/settings/settings-tabs";
import { gestureSource, type TabChangeSource } from "@/components/navigation";
import type { MainTabId } from "./tab-types";

interface UseSettingsChordParams {
  activeTab: MainTabId;
  onTabChange: (tab: MainTabId, source: TabChangeSource) => void;
  /** Off in a window with no navigation, and while a full-screen gate covers the app. */
  enabled: boolean;
}

/**
 * Ctrl+, (Cmd+, on a Mac): open Settings, and from Settings go back to the page
 * it was opened from — the Terminal when there is none.
 */
export function useSettingsChord({ activeTab, onTabChange, enabled }: UseSettingsChordParams) {
  // The last page that was not Settings. Moving between Settings panels does
  // not change it, so the way back survives a walk through them.
  const returnTabRef = useRef<MainTabId>("terminal");
  useEffect(() => {
    if (!isSettingsTabId(activeTab)) returnTabRef.current = activeTab;
  }, [activeTab]);

  useEffect(() => {
    if (!enabled) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (!matchesChord(e, GLOBAL_CHORDS.openSettings)) return;
      e.preventDefault();
      e.stopPropagation();
      // A held key repeats; toggling on each repeat would flash both pages.
      if (e.repeat) return;
      onTabChange(isSettingsTabId(activeTab) ? returnTabRef.current : "settings", gestureSource());
    };
    // Capture, so the chord is taken before the focused terminal sees the key.
    window.addEventListener("keydown", onKeyDown, { capture: true });
    return () => window.removeEventListener("keydown", onKeyDown, { capture: true });
  }, [activeTab, enabled, onTabChange]);
}
