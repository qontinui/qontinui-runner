import { useCallback, useState } from "react";

import { requestTerminalFocus } from "@/components/terminal/terminalFocusRequest";

interface SetupFinishDeps {
  /** Store that the setup is done and close the wizard. */
  completeSetup: () => Promise<void>;
  showTerminal: () => void;
}

/**
 * The wizard's Finish button: the wizard has opened the chosen project, or says
 * in `notice` why it could not. Either way the Terminal comes next. The notice
 * lives here because the wizard is gone by the time it is read.
 */
export function useSetupFinish({ completeSetup, showTerminal }: SetupFinishDeps) {
  const [notice, setNotice] = useState<string | null>(null);

  const finish = useCallback(
    async (next: string | null) => {
      setNotice(next);
      showTerminal();
      await completeSetup();
      requestTerminalFocus();
    },
    [completeSetup, showTerminal],
  );
  const dismissNotice = useCallback(() => setNotice(null), []);

  return { notice, dismissNotice, finish };
}
