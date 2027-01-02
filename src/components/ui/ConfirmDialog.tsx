/**
 * ConfirmDialog.tsx
 *
 * Reusable confirmation dialog for actions that require user confirmation.
 * Consistent styling with the runner's design system.
 */

import type { ReactNode } from "react";
import { AlertTriangle, Info, X, Loader2 } from "lucide-react";

type DialogVariant = "warning" | "info" | "danger";

interface ConfirmDialogProps {
  /** Whether the dialog is open */
  open: boolean;
  /** Title for the dialog */
  title: string;
  /** Main message/description */
  message: string;
  /** Optional secondary description */
  description?: string;
  /** Visual variant of the dialog */
  variant?: DialogVariant;
  /** Text for the confirm button */
  confirmText?: string;
  /** Text for the cancel button */
  cancelText?: string;
  /** Whether an action is in progress */
  isLoading?: boolean;
  /** Called when the dialog is closed (cancel or backdrop click) */
  onClose: () => void;
  /** Called when user confirms */
  onConfirm: () => void;
  /** Extra content under the message (e.g. a list of what the action covers). */
  children?: ReactNode;
  /** Hide the confirm button — for a dialog that is only REPORTING a result. */
  hideConfirm?: boolean;
  /** `data-ui-bridge-id` for the dialog panel. */
  dialogId?: string;
  /** `data-ui-bridge-id` for the confirm button. */
  confirmId?: string;
  /** `data-ui-bridge-id` for the cancel button. */
  cancelId?: string;
}

const variantStyles: Record<
  DialogVariant,
  {
    headerBg: string;
    iconColor: string;
    titleColor: string;
    buttonBg: string;
    buttonHover: string;
    Icon: typeof AlertTriangle | typeof Info;
  }
> = {
  warning: {
    headerBg: "bg-amber-500/10",
    iconColor: "text-amber-400",
    titleColor: "text-amber-400",
    buttonBg: "bg-amber-600",
    buttonHover: "hover:bg-amber-500",
    Icon: AlertTriangle,
  },
  info: {
    headerBg: "bg-blue-500/10",
    iconColor: "text-blue-400",
    titleColor: "text-blue-400",
    buttonBg: "bg-blue-600",
    buttonHover: "hover:bg-blue-500",
    Icon: Info,
  },
  danger: {
    headerBg: "bg-red-500/10",
    iconColor: "text-red-400",
    titleColor: "text-red-400",
    buttonBg: "bg-red-600",
    buttonHover: "hover:bg-red-500",
    Icon: AlertTriangle,
  },
};

export function ConfirmDialog({
  open,
  title,
  message,
  description,
  variant = "warning",
  confirmText = "Confirm",
  cancelText = "Cancel",
  isLoading = false,
  onClose,
  onConfirm,
  children,
  hideConfirm = false,
  dialogId,
  confirmId,
  cancelId,
}: ConfirmDialogProps) {
  if (!open) return null;

  const styles = variantStyles[variant];
  const { Icon } = styles;

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center">
      {/* Backdrop */}
      <div
        className="absolute inset-0 bg-black/50"
        onClick={isLoading ? undefined : onClose}
        onKeyDown={(e) => {
          if (e.key === "Escape" && !isLoading) onClose();
        }}
        role="button"
        tabIndex={-1}
        aria-label="Close dialog"
      />

      {/* Dialog */}
      <div
        data-ui-bridge-id={dialogId}
        role="dialog"
        aria-modal="true"
        aria-label={title}
        className="relative bg-zinc-900 border border-zinc-700 rounded-lg shadow-xl w-full max-w-md mx-4 overflow-hidden"
      >
        {/* Header */}
        <div
          className={`flex items-center justify-between px-6 py-4 border-b border-zinc-700 ${styles.headerBg}`}
        >
          <div className="flex min-w-0 items-center gap-2">
            <Icon className={`shrink-0 w-5 h-5 ${styles.iconColor}`} />
            <h3 className={`min-w-0 break-words text-lg font-semibold ${styles.titleColor}`}>
              {title}
            </h3>
          </div>
          <button
            onClick={onClose}
            disabled={isLoading}
            className="p-1 text-zinc-400 hover:text-zinc-200 transition-colors disabled:opacity-50"
          >
            <X className="w-5 h-5" />
          </button>
        </div>

        {/* Content */}
        <div className="p-6 space-y-3">
          <p className="break-words text-zinc-300">{message}</p>
          {description && <p className="text-sm text-zinc-400">{description}</p>}
          {children}
        </div>

        {/* Footer */}
        <div className="flex items-center justify-end gap-3 px-6 py-4 border-t border-zinc-700 bg-zinc-800/50">
          <button
            data-ui-bridge-id={cancelId}
            onClick={onClose}
            disabled={isLoading}
            className="px-4 py-2 text-sm font-medium text-zinc-300 hover:text-zinc-100 transition-colors disabled:opacity-50"
          >
            {cancelText}
          </button>
          {!hideConfirm && (
            <button
              data-ui-bridge-id={confirmId}
              onClick={onConfirm}
              disabled={isLoading}
              className={`flex items-center gap-2 px-4 py-2 text-sm font-medium ${styles.buttonBg} ${styles.buttonHover} text-white rounded-md transition-colors disabled:opacity-50`}
            >
              {isLoading ? (
                <>
                  <Loader2 className="w-4 h-4 animate-spin" />
                  Loading...
                </>
              ) : (
                confirmText
              )}
            </button>
          )}
        </div>
      </div>
    </div>
  );
}
