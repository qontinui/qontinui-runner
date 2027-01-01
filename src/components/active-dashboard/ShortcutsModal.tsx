/**
 * ShortcutsModal Component
 *
 * Displays available keyboard shortcuts for the dashboard.
 * Opened/closed with the "?" key.
 */

import * as Dialog from "@radix-ui/react-dialog";
import { useFocusReturn } from "@/lib/focusReturn";

/**
 * A single shortcut entry for display.
 */
interface ShortcutEntry {
  keys: string[];
  description: string;
}

const SHORTCUTS: ShortcutEntry[] = [
  { keys: ["?"], description: "Toggle this shortcuts modal" },
  { keys: ["Ctrl", "1-8"], description: "Switch to widget by position" },
  { keys: ["Ctrl", "R"], description: "Refresh dashboard data" },
  { keys: ["Esc"], description: "Close modal / dismiss overlay" },
];

/**
 * Props for ShortcutsModal.
 */
interface ShortcutsModalProps {
  /** Whether the modal is open */
  isOpen: boolean;
  /** Callback to close the modal */
  onClose: () => void;
}

/**
 * Renders a keyboard key badge.
 */
function KeyBadge({ label }: { label: string }) {
  return (
    <kbd className="inline-flex items-center justify-center min-w-[28px] h-7 px-2 text-xs font-mono font-semibold text-foreground bg-muted border border-border rounded-md shadow-xs">
      {label}
    </kbd>
  );
}

export function ShortcutsModal({ isOpen, onClose }: ShortcutsModalProps) {
  const focusReturn = useFocusReturn();

  if (!isOpen) return null;

  return (
    <Dialog.Root open onOpenChange={(next) => !next && onClose()}>
      <div className="fixed inset-0 z-50 flex items-center justify-center">
        <Dialog.Overlay className="absolute inset-0 bg-black/50" />
        <Dialog.Content
          {...focusReturn}
          aria-modal="true"
          aria-describedby={undefined}
          className="relative bg-card border border-border rounded-xl shadow-2xl w-full max-w-md mx-4 overflow-hidden focus:outline-none"
        >
          {/* Header */}
          <div className="flex items-center justify-between px-5 py-4 border-b border-border">
            <Dialog.Title asChild>
              <h2 className="text-base font-semibold text-foreground">Keyboard Shortcuts</h2>
            </Dialog.Title>
            <button
              onClick={onClose}
              className="flex items-center justify-center w-7 h-7 rounded-md text-muted-foreground hover:text-foreground hover:bg-muted transition-colors focus-visible:outline-hidden focus-visible:ring-2 focus-visible:ring-primary/50"
              aria-label="Close shortcuts modal"
            >
              <svg
                className="w-4 h-4"
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                strokeWidth="2"
                strokeLinecap="round"
                strokeLinejoin="round"
              >
                <line x1="18" y1="6" x2="6" y2="18" />
                <line x1="6" y1="6" x2="18" y2="18" />
              </svg>
            </button>
          </div>

          {/* Shortcuts Grid */}
          <div className="px-5 py-4 space-y-3">
            {SHORTCUTS.map((shortcut) => (
              <div key={shortcut.description} className="flex items-center justify-between gap-4">
                <span className="text-sm text-muted-foreground">{shortcut.description}</span>
                <div className="flex items-center gap-1 shrink-0">
                  {shortcut.keys.map((key, i) => (
                    <span key={key} className="flex items-center gap-1">
                      {i > 0 && <span className="text-xs text-muted-foreground">+</span>}
                      <KeyBadge label={key} />
                    </span>
                  ))}
                </div>
              </div>
            ))}
          </div>

          {/* Footer */}
          <div className="px-5 py-3 border-t border-border">
            <p className="text-xs text-muted-foreground text-center">
              Shortcuts are disabled when typing in an input field
            </p>
          </div>
        </Dialog.Content>
      </div>
    </Dialog.Root>
  );
}
