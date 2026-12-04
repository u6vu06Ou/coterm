import { AlertTriangle, PlugZap, Plus } from "lucide-react";
import { useI18n } from "../i18n";
import type { RemoteTerminalState } from "./model";

export function RemoteTerminalStatusBanner({
  state,
  machineName,
  onOpenNew,
  isDesktop = false,
}: {
  state: RemoteTerminalState;
  machineName: string;
  onOpenNew: () => void;
  isDesktop?: boolean;
}): React.JSX.Element | null {
  const { t } = useI18n();
  if (state === "attached") return null;
  if (state === "exited") return null;
  if (state === "lost") {
    return (
      <div className="remote-terminal-banner lost" role="alert">
        <AlertTriangle size={15} aria-hidden="true" />
        <span>{t(isDesktop ? "remote.terminal.desktopLost" : "remote.terminal.lost")}</span>
        {!isDesktop && (
          <button data-action-id="remote.terminal.lost.open" type="button" onClick={onOpenNew}>
            <Plus size={13} aria-hidden="true" />{t("remote.terminal.openNew")}
          </button>
        )}
      </div>
    );
  }
  return (
    <div className="remote-terminal-banner detached" role="status" aria-live="polite">
      <PlugZap size={15} aria-hidden="true" />
      <span>{t("remote.terminal.detached", { name: machineName })}</span>
    </div>
  );
}
