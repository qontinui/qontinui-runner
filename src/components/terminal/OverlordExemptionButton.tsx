/**
 * The "Hands off" button on a session window (`./overlordExemption.ts`): a
 * quiet "Automatic" toggle while the fleet looks after the session, a lit chip
 * while it is exempt, a disabled `?` while that cannot be read. Mounted in every
 * header `PendingMessagesBadge` is mounted in, directly before it, for local
 * tabs: the runner that hosts a session owns its exemption.
 *
 * It never leaves the header. In a zone below the collapse width its words hide
 * and the icon alone carries the state.
 */

import { Bot, BotOff } from "lucide-react";

import {
  exemptionText,
  useOverlordExemption,
  type ExemptionSave,
  type ExemptionState,
} from "./overlordExemption";
import { sessionOrgControlAttrs } from "./sessionOrgControls";
import { ZONE_HOVER_FULL_ONLY_CLASS } from "./zone-grid/headerReserve";

const WORDS = { off: "Automatic", exempt: "Hands off until you press" } as const;

const CHIP_CLASS =
  "relative flex items-center gap-0.5 min-w-[18px] min-h-[14px] overflow-hidden text-[8px] px-1 py-0 rounded font-mono transition-colors";

function chipTone(state: ExemptionState, save: ExemptionSave): string {
  if (save.error !== null) return "text-[#f7768e] bg-[#f7768e]/15";
  if (state.kind === "exempt") return "text-[#e0af68] bg-[#e0af68]/15";
  return state.kind === "off" ? "text-[#565f89]" : "text-[#565f89] bg-[#565f89]/15";
}

/** What the button and the Session Manager's row marker both draw. */
function ChipFace({ state, words }: { state: ExemptionState; words: string | null }) {
  if (state.kind === "unreadable") {
    return <span className="w-2.5 shrink-0 text-center leading-[10px]">?</span>;
  }
  const Icon = state.kind === "exempt" ? BotOff : Bot;
  return (
    <>
      <Icon className="w-2.5 h-2.5 shrink-0" aria-hidden />
      {words !== null && <span className={`truncate ${ZONE_HOVER_FULL_ONLY_CLASS}`}>{words}</span>}
      {state.changedBy && (
        <span
          data-exemption-by-session
          className="absolute top-0 right-0 w-1 h-1 rounded-full bg-[#ff9e64]"
        />
      )}
    </>
  );
}

export function OverlordExemptionButton({
  claudeSessionId,
}: {
  claudeSessionId: string | null | undefined;
}) {
  const control = useOverlordExemption(claudeSessionId);
  if (!control || !claudeSessionId) return null;
  const { state, save, toggle } = control;
  const text = exemptionText(state, save);
  const unreadable = state.kind === "unreadable";
  return (
    <button
      type="button"
      {...sessionOrgControlAttrs("overlordExempt", claudeSessionId)}
      data-exemption-state={state.kind}
      aria-pressed={unreadable ? undefined : state.kind === "exempt"}
      aria-label={text}
      title={text}
      // Not `disabled`: that drops the keyboard focus on every press, and hides
      // the reason for `?` from the keyboard. `toggle` ignores such a press.
      aria-disabled={unreadable || save.saving}
      onMouseDown={(e) => e.stopPropagation()}
      onDoubleClick={(e) => e.stopPropagation()}
      onClick={(e) => {
        e.stopPropagation();
        toggle();
      }}
      className={`${CHIP_CLASS} ${chipTone(state, save)} ${
        unreadable ? "" : "hover:text-[#a9b1d6] hover:bg-[#2a2d3d]"
      } ${save.saving ? "opacity-50" : ""}`}
    >
      <ChipFace state={state} words={unreadable ? null : WORDS[state.kind]} />
    </button>
  );
}

/**
 * The state on a Session Manager row, in all its states; tmux mode shows no
 * other sign of a session that is not on screen. The row is itself a button, so
 * the press is on its menu ({@link OverlordExemptionMenuItem}).
 */
export function OverlordExemptionMarker({ claudeSessionId }: { claudeSessionId: string }) {
  const control = useOverlordExemption(claudeSessionId);
  if (!control) return null;
  const { state, save } = control;
  const text = exemptionText(state, save);
  return (
    <span
      data-testid={`session-exemption-${claudeSessionId}`}
      data-exemption-state={state.kind}
      role="img"
      title={text}
      aria-label={text}
      className={`${CHIP_CLASS} shrink-0 ${chipTone(state, save)}`}
    >
      <ChipFace state={state} words={state.kind === "exempt" ? "Hands off" : null} />
    </span>
  );
}

/** The same press as an entry of a Session Manager row's menu. */
export function OverlordExemptionMenuItem({
  claudeSessionId,
  className,
  close,
}: {
  claudeSessionId: string;
  className: string;
  close: () => void;
}) {
  const control = useOverlordExemption(claudeSessionId);
  if (!control) return null;
  const { state, save, toggle } = control;
  const text = exemptionText(state, save);
  const disabled = state.kind === "unreadable" || save.saving;
  return (
    <button
      type="button"
      role="menuitem"
      {...sessionOrgControlAttrs("sessionMenuOverlordExempt", claudeSessionId)}
      disabled={disabled}
      title={text}
      onClick={(e) => {
        e.stopPropagation();
        toggle();
        close();
      }}
      className={className}
    >
      {state.kind === "exempt" ? (
        <Bot className="w-3 h-3 shrink-0" aria-hidden />
      ) : (
        <BotOff className="w-3 h-3 shrink-0" aria-hidden />
      )}
      {state.kind === "exempt"
        ? "Hands off is on: turn it off"
        : state.kind === "off"
          ? "Hands off this session"
          : "Hands off: unknown"}
    </button>
  );
}
