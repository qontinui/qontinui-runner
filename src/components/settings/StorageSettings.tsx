import { useState, useEffect } from "react";
import { invoke } from "@tauri-apps/api/core";
import { HardDrive, FolderOpen, Trash2, Trash, Loader2 } from "lucide-react";
import { SectionHeader } from "./SectionHeader";
import { getAccentColors } from "@/design-system";
import type { StorageUsage, StoragePaths, LogFunction } from "./types";
import { confirmAction } from "@/components/ui/confirmAction";
import { ActionResultLine, type ActionResult } from "@/components/ui/ActionResultLine";
import { counted } from "@/lib/counted";
import { describeThrown } from "@/lib/utils";

interface TauriResult<T> {
  success: boolean;
  data?: T;
  message?: string;
}

interface StorageUsageData {
  screenshots_mb: number;
  videos_mb: number;
  screenshot_count: number;
  video_count: number;
}

interface StoragePathsData {
  screenshot_path: string;
  video_path: string;
  max_screenshot_mb: number;
  max_video_mb: number;
  auto_cleanup: boolean;
}

type StorageKind = "screenshots" | "videos";

const NOUN: Record<StorageKind, string> = { screenshots: "screenshot", videos: "video" };

/** What a deletion did (`Deletion` in `src-tauri/src/storage/mod.rs`). */
interface Deletion {
  deleted: number;
  left: number;
  problem: string | null;
}

/** `null` when the storage could not be read: unknown is not 0. */
async function readUsage(): Promise<StorageUsage | null> {
  try {
    const { success, data, message } =
      await invoke<TauriResult<StorageUsageData>>("get_local_storage_usage");
    if (!success || !data) throw new Error(message ?? "no answer");
    const usage: StorageUsage = {
      screenshots: data.screenshots_mb,
      videos: data.videos_mb,
      screenshotCount: data.screenshot_count,
      videoCount: data.video_count,
    };
    if (!Object.values(usage).every(Number.isFinite)) throw new Error("a number is missing");
    return usage;
  } catch (err) {
    console.error("Failed to read the storage usage:", err);
    return null;
  }
}

/** How many are old enough to be deleted; `null` when that could not be read. */
async function countOld(type: StorageKind, days: number): Promise<number | null> {
  try {
    const { data } = await invoke<TauriResult<{ count: number }>>("count_old_sessions", {
      storageType: type,
      olderThanDays: days,
    });
    return data && Number.isFinite(data.count) ? data.count : null;
  } catch (err) {
    console.error(`Failed to count old ${type}:`, err);
    return null;
  }
}

/** `12 screenshots and 3 videos`, without the kind there is none of. */
function files(screenshots: number, videos: number): string {
  return [
    screenshots > 0 && counted(screenshots, "screenshot"),
    videos > 0 && counted(videos, "video"),
  ]
    .filter(Boolean)
    .join(" and ");
}

function megabytes(mb: number): string {
  return mb < 1 ? "less than 1 MB" : `${Math.round(mb)} MB`;
}

/** The line after a deletion: what is gone, what is left, and why. */
function describeDeletion(
  screenshots: Deletion | undefined,
  videos: Deletion | undefined,
  reason: string | undefined,
): string {
  const gone = files(screenshots?.deleted ?? 0, videos?.deleted ?? 0);
  const left = files(screenshots?.left ?? 0, videos?.left ?? 0);
  const done = gone ? `${gone} deleted.` : "Nothing was deleted.";
  if (!reason) return done;
  return left
    ? `${done} Still there: ${left}. Reason: ${reason}`
    : `${done} Something could not be deleted. Reason: ${reason}`;
}

interface StorageSettingsProps {
  onLog: LogFunction;
}

export function StorageSettings({ onLog }: StorageSettingsProps) {
  const [storageUsage, setStorageUsage] = useState<StorageUsage>({
    screenshots: 0,
    videos: 0,
    screenshotCount: 0,
    videoCount: 0,
  });
  const [storagePaths, setStoragePaths] = useState<StoragePaths>({
    screenshot_path: "",
    video_path: "",
    max_screenshot_mb: 500,
    max_video_mb: 500,
    auto_cleanup: true,
  });
  const [storageLoading, setStorageLoading] = useState(false);
  /** From the click until the deletion has ended, the question included. */
  const [busy, setBusy] = useState(false);
  const [outcome, setOutcome] = useState<ActionResult | null>(null);

  const loadStorageInfo = async () => {
    try {
      setStorageLoading(true);

      const usage = await readUsage();
      if (usage) setStorageUsage(usage);

      const pathsResult = await invoke<TauriResult<StoragePathsData>>("get_storage_paths");
      if (pathsResult && pathsResult.success && pathsResult.data) {
        setStoragePaths({
          screenshot_path: pathsResult.data.screenshot_path || "",
          video_path: pathsResult.data.video_path || "",
          max_screenshot_mb: pathsResult.data.max_screenshot_mb || 500,
          max_video_mb: pathsResult.data.max_video_mb || 500,
          auto_cleanup: pathsResult.data.auto_cleanup ?? true,
        });
      }
    } catch (err) {
      console.error("Failed to load storage info:", err);
    } finally {
      setStorageLoading(false);
    }
  };

  useEffect(() => {
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) void loadStorageInfo();
    });
    return () => {
      cancelled = true;
    };
  }, []);

  /** One line on the page, and the same line in the log. */
  const report = (ok: boolean, message: string) => {
    setOutcome({ ok, text: message });
    onLog(ok ? "success" : "error", message);
  };

  const handleDeleteOldSessions = async (type: StorageKind, days: number) => {
    setBusy(true);
    setOutcome(null);
    try {
      const count = await countOld(type, days);
      if (count === 0) {
        report(true, `There are no ${type} older than ${days} days. Nothing to delete.`);
        return;
      }
      const lost =
        count === null
          ? `All ${type} older than ${days} days are deleted.`
          : `${counted(count, NOUN[type])} ${count === 1 ? "is" : "are"} deleted.`;
      const yes = await confirmAction({
        title: `Delete ${type} older than ${days} days?`,
        message: `${lost} Newer ones stay. This cannot be undone.`,
        confirmText: "Delete",
      });
      if (!yes) return;

      const result = await invoke<TauriResult<Deletion>>("delete_old_sessions", {
        storageType: type,
        olderThanDays: days,
      });
      report(
        result.success,
        type === "screenshots"
          ? describeDeletion(result.data, undefined, result.message)
          : describeDeletion(undefined, result.data, result.message),
      );
      await loadStorageInfo();
    } catch (err) {
      console.error("Failed to delete old sessions:", err);
      report(false, `The ${type} were not deleted: ${describeThrown(err, "unknown reason")}`);
    } finally {
      setBusy(false);
    }
  };

  const handleClearAllStorage = async () => {
    setBusy(true);
    setOutcome(null);
    try {
      // Read again: what the page shows may be from before the last run.
      const usage = await readUsage();
      if (usage && usage.screenshotCount + usage.videoCount === 0) {
        report(true, "There are no screenshots or videos. Nothing to delete.");
        return;
      }
      const lost = usage
        ? `${files(usage.screenshotCount, usage.videoCount)} (${megabytes(usage.screenshots + usage.videos)}) ${
            usage.screenshotCount + usage.videoCount === 1 ? "is" : "are"
          } deleted.`
        : "All screenshots and videos that Qontinui saved on this computer are deleted.";
      const yes = await confirmAction({
        title: "Delete all screenshots and videos?",
        message: `${lost} Your projects are not touched. This cannot be undone.`,
        confirmText: "Delete all",
      });
      if (!yes) return;

      const result =
        await invoke<TauriResult<{ screenshots: Deletion; videos: Deletion }>>("clear_all_storage");
      report(
        result.success,
        describeDeletion(result.data?.screenshots, result.data?.videos, result.message),
      );
      await loadStorageInfo();
    } catch (err) {
      console.error("Failed to clear storage:", err);
      report(
        false,
        `The screenshots and videos were not deleted: ${describeThrown(err, "unknown reason")}`,
      );
    } finally {
      setBusy(false);
    }
  };

  const handleOpenStorageFolder = async (type: "screenshots" | "videos") => {
    try {
      const path = type === "screenshots" ? storagePaths.screenshot_path : storagePaths.video_path;
      await invoke("open_folder", { path });
    } catch (err) {
      console.error("Failed to open folder:", err);
      onLog("error", `Failed to open folder: ${err}`);
    }
  };

  return (
    <div className="space-y-6">
      <SectionHeader
        title="Storage"
        description="Manage local storage for screenshots and videos captured during automation sessions. Monitor usage and clean up old files."
        icon={<HardDrive className="w-6 h-6" />}
      />

      <div className="space-y-4 rounded-lg bg-card/50 p-4">
        <div className="flex items-center gap-2">
          <HardDrive className="w-4 h-4 text-primary" />
          <h4 className="font-medium text-sm">Local Storage</h4>
          {storageLoading && <Loader2 className="w-3.5 h-3.5 animate-spin text-muted-foreground" />}
        </div>

        <div className="space-y-4">
          <div>
            <div
              data-content-role="heading"
              data-content-label="storage usage heading"
              className="text-xs font-medium mb-2"
            >
              Storage Usage
            </div>

            {/* Screenshots */}
            <div className="space-y-2 mb-4">
              <div className="flex items-center justify-between text-sm">
                <span
                  data-content-role="label"
                  data-content-label="screenshots label"
                  className="text-muted-foreground"
                >
                  Screenshots
                </span>
                <span
                  data-content-role="metric"
                  data-content-label="screenshots usage"
                  className="font-medium"
                >
                  {storageUsage.screenshots.toFixed(2)} MB / {storagePaths.max_screenshot_mb} MB (
                  {storageUsage.screenshotCount} files)
                </span>
              </div>
              <div className="w-full bg-muted rounded-full h-2">
                <div
                  className="bg-primary h-2 rounded-full transition-all"
                  style={{
                    width: `${Math.min(
                      100,
                      (storageUsage.screenshots / storagePaths.max_screenshot_mb) * 100,
                    )}%`,
                  }}
                ></div>
              </div>
            </div>

            {/* Videos */}
            <div className="space-y-2">
              <div className="flex items-center justify-between text-sm">
                <span
                  data-content-role="label"
                  data-content-label="videos label"
                  className="text-muted-foreground"
                >
                  Videos
                </span>
                <span
                  data-content-role="metric"
                  data-content-label="videos usage"
                  className="font-medium"
                >
                  {storageUsage.videos.toFixed(2)} MB / {storagePaths.max_video_mb} MB (
                  {storageUsage.videoCount} files)
                </span>
              </div>
              <div className="w-full bg-muted rounded-full h-2">
                <div
                  className="bg-primary h-2 rounded-full transition-all"
                  style={{
                    width: `${Math.min(
                      100,
                      (storageUsage.videos / storagePaths.max_video_mb) * 100,
                    )}%`,
                  }}
                ></div>
              </div>
            </div>
          </div>

          {/* Storage Paths */}
          <div className="space-y-2">
            <div
              data-content-role="heading"
              data-content-label="storage locations heading"
              className="text-xs font-medium"
            >
              Storage Locations
            </div>
            <div className="space-y-2 text-xs">
              <div className="flex items-center justify-between">
                <span className="text-muted-foreground">Screenshots:</span>
                <div className="flex items-center gap-2">
                  <code className="px-2 py-1 bg-muted rounded text-xs max-w-md truncate">
                    {storagePaths.screenshot_path || "~/qontinui/screenshots/"}
                  </code>
                  <button
                    onClick={() => handleOpenStorageFolder("screenshots")}
                    className="px-2 py-1 bg-primary/10 hover:bg-primary/20 text-primary rounded-md transition-colors"
                    title="Open folder"
                  >
                    <FolderOpen className="w-3 h-3" />
                  </button>
                </div>
              </div>
              <div className="flex items-center justify-between">
                <span className="text-muted-foreground">Videos:</span>
                <div className="flex items-center gap-2">
                  <code className="px-2 py-1 bg-muted rounded text-xs max-w-md truncate">
                    {storagePaths.video_path || "~/qontinui/videos/"}
                  </code>
                  <button
                    onClick={() => handleOpenStorageFolder("videos")}
                    className="px-2 py-1 bg-primary/10 hover:bg-primary/20 text-primary rounded-md transition-colors"
                    title="Open folder"
                  >
                    <FolderOpen className="w-3 h-3" />
                  </button>
                </div>
              </div>
            </div>
          </div>

          {/* Cleanup Actions */}
          <div className="space-y-2">
            <div
              data-content-role="heading"
              data-content-label="storage cleanup heading"
              className="text-xs font-medium"
            >
              Storage Cleanup
            </div>
            <ActionResultLine result={outcome} className="text-xs" />
            <div className="flex flex-wrap gap-2">
              <button
                onClick={() => handleDeleteOldSessions("screenshots", 30)}
                disabled={busy}
                className={`px-2.5 py-1.5 ${getAccentColors("amber").bg} hover:bg-amber-500/20 ${getAccentColors("amber").text} rounded-md transition-colors flex items-center gap-1.5 text-xs`}
              >
                <Trash2 className="w-3.5 h-3.5" />
                Delete Screenshots (30+ days)
              </button>
              <button
                onClick={() => handleDeleteOldSessions("videos", 30)}
                disabled={busy}
                className={`px-2.5 py-1.5 ${getAccentColors("amber").bg} hover:bg-amber-500/20 ${getAccentColors("amber").text} rounded-md transition-colors flex items-center gap-1.5 text-xs`}
              >
                <Trash2 className="w-3.5 h-3.5" />
                Delete Videos (30+ days)
              </button>
              <button
                onClick={handleClearAllStorage}
                disabled={busy}
                className={`px-2.5 py-1.5 ${getAccentColors("red").bg} hover:bg-red-500/20 ${getAccentColors("red").text} rounded-md transition-colors flex items-center gap-1.5 text-xs`}
              >
                <Trash className="w-3.5 h-3.5" />
                Clear All Storage
              </button>
            </div>
          </div>

          <div className="p-3 bg-primary/5 rounded-lg">
            <div className="text-xs text-muted-foreground">
              <strong className="text-foreground">Storage Info:</strong> Screenshots and videos are
              organized by session. Auto-cleanup removes oldest sessions when storage limits are
              reached. Files are stored locally on your machine at the paths shown above.
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}
