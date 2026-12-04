import type { TerminalWriteInput } from "@shared/types";
import { getRemoteApi, sendRemoteTerminalInput } from "./remote/model";
import { useRemoteStore } from "./remote/store";

/** Write to the renderer-facing pane id. Remote tabs use a `remote:` key so
 * composer/toolbar callers can share this with local panes without accidentally
 * sending remote text to the selected local PTY. */
export async function writeTerminalPaneInput(input: TerminalWriteInput): Promise<void> {
  const tab = useRemoteStore.getState().tabs.find((candidate) => candidate.key === input.terminalId);
  if (!tab) {
    if (input.terminalId.startsWith("remote:")) throw new Error("Remote terminal is unavailable.");
    await window.aiTerminal.writeTerminal(input);
    return;
  }
  const sent = await sendRemoteTerminalInput(
    getRemoteApi(),
    tab.machineId,
    tab.terminalId,
    tab.state,
    input.data,
  );
  if (!sent) throw new Error("Remote terminal is disconnected; wait for it to reconnect.");
}
