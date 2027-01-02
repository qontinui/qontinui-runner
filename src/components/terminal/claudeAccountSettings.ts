/**
 * The Claude accounts of this machine as Settings has them: their folders and
 * their launch commands. Read once per WINDOW, because every Terminal page needs
 * them, and read again when the runner says that the saved file changed, and when
 * the window gets the focus.
 */

import { useSyncExternalStore } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { CommandResponse } from "./types";

/** Mirrors `CLAUDE_ACCOUNTS_CHANGED_EVENT` in `claude_accounts.rs`. */
export const CLAUDE_ACCOUNTS_CHANGED_EVENT = "claude-accounts-changed";

export interface ClaudeAccountSettings {
  configDirs: string[];
  /** Launch command by account folder, for the accounts that have their own. */
  launchCommands: Record<string, string>;
  /** The folders were read. Before that, no folders does not mean no accounts. */
  loaded: boolean;
  /** The last read failed. What an earlier one found is kept. */
  failed: boolean;
}

const UNREAD: ClaudeAccountSettings = {
  configDirs: [],
  launchCommands: {},
  loaded: false,
  failed: false,
};

let current = UNREAD;
let asked = false;
let reading = false;
let again = false;
let following: Promise<unknown> | null = null;
const listeners = new Set<() => void>();

async function readField<T>(command: string, field: string): Promise<T> {
  const result = await invoke<CommandResponse>(command);
  const value = (result?.data as Record<string, unknown> | undefined)?.[field];
  if (!result?.success || value == null) {
    throw new Error(result?.message || `${command} answered without ${field}`);
  }
  return value as T;
}

/** Follow changes, once per window. Before the first read, so that none is missed. */
function follow(): Promise<unknown> {
  following ??= listen(CLAUDE_ACCOUNTS_CHANGED_EVENT, refreshClaudeAccountSettings).catch((err) => {
    console.warn("[claude-accounts] changes cannot be followed:", err);
    // The next read tries again.
    following = null;
  });
  return following;
}

/** Another runner of this machine can change the saved file, and tells only its own windows. */
function readWhenBack(): void {
  if (!reading) refreshClaudeAccountSettings();
}

async function read(): Promise<void> {
  reading = true;
  asked = true;
  // Adding the same listener again does nothing.
  window.addEventListener("focus", readWhenBack);
  await follow();
  do {
    again = false;
    const [dirs, commands] = await Promise.allSettled([
      readField<string[]>("get_claude_config_dirs", "dirs"),
      readField<Record<string, string>>("get_claude_account_launch_commands", "commands"),
    ]);
    const failed = dirs.status === "rejected" || commands.status === "rejected";
    for (const part of [dirs, commands]) {
      if (part.status === "rejected") {
        console.warn("[claude-accounts] could not be read:", part.reason);
      }
    }
    const next = {
      configDirs: dirs.status === "fulfilled" ? dirs.value : current.configDirs,
      launchCommands: commands.status === "fulfilled" ? commands.value : current.launchCommands,
      loaded: current.loaded || dirs.status === "fulfilled",
      failed,
    };
    // What did not change shows nothing anew.
    if (JSON.stringify(next) !== JSON.stringify(current)) current = next;
    // The next page that needs them asks again.
    asked = !failed;
    for (const listener of listeners) listener();
  } while (again);
  reading = false;
}

/** Read again, after the read under way if there is one: it may have passed the change. */
export function refreshClaudeAccountSettings(): void {
  if (reading) again = true;
  else void read();
}

/** Read the accounts unless this window already has. */
export function loadClaudeAccountSettingsOnce(): void {
  if (!asked) refreshClaudeAccountSettings();
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

const snapshot = () => current;

/** The accounts as last read. Showing them reads nothing. */
export function useClaudeAccountSettings(): ClaudeAccountSettings {
  return useSyncExternalStore(subscribe, snapshot, snapshot);
}

/** Test seam: forget this window's answer. */
export function __resetClaudeAccountSettingsForTest(): void {
  current = UNREAD;
  asked = false;
  reading = false;
  again = false;
  following = null;
  window.removeEventListener("focus", readWhenBack);
}
