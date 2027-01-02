import { Info } from "lucide-react";

interface SetupNoticeProps {
  notice: string;
  onDismiss: () => void;
}

/**
 * The setup's advisory banner. The wizard shows it above its steps, and the app
 * shows it after the wizard has closed when its end has something to say.
 */
export function SetupNotice({ notice, onDismiss }: SetupNoticeProps) {
  return (
    <div
      id="setup-wizard-notice"
      role="status"
      className="flex items-start gap-2 p-3 rounded-md bg-muted/40 border border-border/50"
    >
      <Info className="w-4 h-4 text-muted-foreground shrink-0 mt-0.5" />
      <div className="text-xs text-muted-foreground flex-1 min-w-0">{notice}</div>
      <button
        onClick={onDismiss}
        aria-label="Dismiss notice"
        className="text-muted-foreground hover:text-foreground shrink-0"
      >
        &times;
      </button>
    </div>
  );
}
