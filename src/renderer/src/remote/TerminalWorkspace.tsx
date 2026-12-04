import { useEffect, useRef } from "react";
import { useAppStore } from "../store/app-store";
import { infoForRemoteTab } from "./terminal-info";
import { TerminalDock, XtermPane } from "../components/TerminalDock";
import { measureRemotePaneSize } from "./machine-input";
import { errorText } from "../error-text";
import type { RemotePaneBinding } from "./model";
import {
  closeRemoteTerminal,
  replaceLostRemoteTerminal,
  selectRemoteTerminal,
  startRemoteRuntime,
  useRemoteStore,
  type RemoteTerminalTab,
} from "./store";

const NO_REMOTE_ACTIVITY = (_terminalId: string): void => undefined;
const UNUSED_ATTACHMENT = (_file: File): Promise<{ localPath: string }> =>
  Promise.reject(new Error("Attachments are local-terminal only."));

function RemoteSurface({ tab }: { tab: RemoteTerminalTab }): React.JSX.Element {
  const appTheme = useAppStore((state) => state.settings?.theme ?? "dark");
  const selectedKey = useRemoteStore((state) => state.selectedKey);
  const binding: RemotePaneBinding = {
    machineId: tab.machineId,
    terminalId: tab.terminalId,
    machineName: tab.machineName,
    color: tab.color,
    state: tab.state,
    isDesktop: tab.desktop,
    onOpenNew: () => {
      void replaceLostRemoteTerminal(tab.key, measureRemotePaneSize()).catch((error: unknown) => {
        useAppStore.getState().setError(errorText(error));
      });
    },
  };
  return (
    <XtermPane
      key={tab.key}
      info={infoForRemoteTab(tab)}
      initialData=""
      initialDataRevision={0}
      initialDataReady={false}
      appTheme={appTheme}
      activeConversationId={null}
      saveAttachment={UNUSED_ATTACHMENT}
      isActive={selectedKey === tab.key}
      isBusy={false}
      ptyState={null}
      onActivate={() => selectRemoteTerminal(tab.key)}
      onActivity={NO_REMOTE_ACTIVITY}
      onClose={() => closeRemoteTerminal(tab.key)}
      ptyCols={tab.cols}
      ptyRows={tab.rows}
      remote={binding}
    />
  );
}

/**
 * Remote tabs are renderer-owned because their PTYs are not in Coterm's local
 * DockLayout/SQLite ledger. Local and remote surface stacks stay mounted in
 * parallel (visibility, not display:none), so output, IME state and scrollback
 * survive tab switches without polling or touching main-owned dock weights.
 */
export function TerminalWorkspace(): React.JSX.Element {
  const tabs = useRemoteStore((state) => state.tabs);
  const selectedKey = useRemoteStore((state) => state.selectedKey);
  const localSelected = useAppStore((state) => state.dockLayout.selectedTerminalId);
  const previousLocal = useRef(localSelected);

  useEffect(() => startRemoteRuntime(), []);
  useEffect(() => {
    if (previousLocal.current !== localSelected) selectRemoteTerminal(null);
    previousLocal.current = localSelected;
  }, [localSelected]);

  return (
    <div className="terminal-workspace-surfaces">
      <div className={`terminal-workspace-surface local${selectedKey ? " inactive" : ""}`}>
        <TerminalDock />
      </div>
      {tabs.length > 0 && (
        <div className={`terminal-workspace-surface remote${selectedKey ? "" : " inactive"}`}>
          <section className="terminal-dock terminal-first-dock remote-terminal-dock">
            <div className="terminal-panes split-single remote-terminal-panes">
              {tabs.map((tab) => (
                <div key={tab.key} className={`remote-terminal-slot${selectedKey === tab.key ? " active" : ""}`}>
                  <RemoteSurface tab={tab} />
                </div>
              ))}
            </div>
          </section>
        </div>
      )}
    </div>
  );
}
