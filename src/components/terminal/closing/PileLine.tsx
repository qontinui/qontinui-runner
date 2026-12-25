/**
 * The line above the terminals about finished sessions that have piled up, on
 * this computer or on another one. There is nothing at all while
 * no computer needs a look, and nothing about what could not be read.
 */

import { AlertTriangle, X } from "lucide-react";
import { describeThrown } from "@/lib/utils";
import { openWebApp } from "@/lib/webApp";
import { sessionOrgControlAttrs } from "../sessionOrgControls";
import { closingList } from "./closingStore";
import { otherComputers } from "./otherComputers";
import { counted } from "./pageWords";
import { HERE, piles } from "./piles";
import { isPutAway, putAwayForToday, usePutAway } from "./putAway";
import { useReadState } from "./readStore";
import { useMinuteClock } from "./useMinuteClock";

/** A click here must not take the keyboard away from the terminal that has it. */
const keepTheFocus = (event: { preventDefault: () => void }) => event.preventDefault();

export function PileLine({
  onShowHere,
  onFailed,
}: {
  /** Opens the list for this computer. */
  onShowHere: () => void;
  onFailed: (message: string) => void;
}) {
  const own = useReadState(closingList);
  const others = useReadState(otherComputers);
  const now = useMinuteClock();
  const putAway = usePutAway();
  const [worst, ...rest] = piles(own, others, now).filter(
    ({ computer }) => !isPutAway(putAway, computer, now),
  );
  if (worst === undefined) return null;

  const openPage = () => {
    openWebApp("/admin/coord/unfinished").catch((e: unknown) =>
      onFailed(describeThrown(e, "The page in the browser could not be opened")),
    );
  };

  return (
    <div
      {...sessionOrgControlAttrs("pileLine")}
      data-computer={worst.computer}
      className="mx-2 mb-1 flex h-7 items-center gap-2 rounded border border-[#e0af68]/35 bg-[#e0af68]/10 px-2.5 text-[11px] text-[#c0caf5]"
    >
      <AlertTriangle className="h-3.5 w-3.5 shrink-0 text-[#e0af68]" aria-hidden />
      <p className="min-w-0 flex-1 truncate" title={worst.says}>
        {worst.says}
      </p>
      {rest.length > 0 && (
        <button
          type="button"
          {...sessionOrgControlAttrs("pileLineOthers")}
          title={["Show all computers in the browser", ...rest.map(({ says }) => says)].join("\n")}
          onMouseDown={keepTheFocus}
          onClick={openPage}
          className="shrink-0 rounded px-1.5 py-0.5 text-[#c0caf5]/70 hover:bg-[#e0af68]/15 hover:text-[#c0caf5]"
        >
          {counted(rest.length, "other computer needs", "other computers need")} a look too
        </button>
      )}
      <button
        type="button"
        {...sessionOrgControlAttrs("pileLineShow")}
        onMouseDown={keepTheFocus}
        onClick={worst.computer === HERE ? onShowHere : openPage}
        className="shrink-0 rounded px-1.5 py-0.5 font-medium text-[#e0af68] hover:bg-[#e0af68]/15"
      >
        Show them
      </button>
      <button
        type="button"
        {...sessionOrgControlAttrs("pileLinePutAway")}
        aria-label="Put this line away until tomorrow"
        title="Put this line away until tomorrow"
        onMouseDown={keepTheFocus}
        onClick={() => putAwayForToday(worst.computer)}
        className="shrink-0 rounded px-1 text-[#e0af68] hover:text-[#c0caf5]"
      >
        <X className="h-3 w-3" />
      </button>
    </div>
  );
}
