import { Laptop, Server } from "lucide-react";
import type { RemoteMachine } from "@shared/remote";
import { useI18n, type MessageKey } from "../i18n";
import { LOCAL_MACHINE_ID, remoteMachineDisabledReason, resolveMachineSelection } from "./machine-picker";

function reasonText(reason: string, t: (key: MessageKey) => string): string {
  return reason === "remote.status.connecting" || reason === "remote.status.offline"
    ? t(reason)
    : reason;
}

export function MachinePicker({
  machines,
  selectedId,
  disabled = false,
  onSelect,
}: {
  machines: readonly RemoteMachine[];
  selectedId: string;
  disabled?: boolean;
  onSelect: (machineId: string) => void;
}): React.JSX.Element {
  const { t } = useI18n();
  const resolvedId = resolveMachineSelection(selectedId, machines);
  return (
    <div className="llm-machine-picker" role="group" aria-label={t("picker.machine.label")}>
      <span className="llm-machine-picker-label">{t("picker.machine.label")}</span>
      <div className="llm-machine-picker-options">
        <button
          data-action-id="picker.machine.local.select"
          data-machine-id={LOCAL_MACHINE_ID}
          type="button"
          className={`llm-machine-option${resolvedId === LOCAL_MACHINE_ID ? " active" : ""}`}
          aria-pressed={resolvedId === LOCAL_MACHINE_ID}
          disabled={disabled}
          onClick={() => onSelect(LOCAL_MACHINE_ID)}
        >
          <Laptop size={14} aria-hidden="true" />
          <span><strong>{t("picker.machine.local")}</strong><small>{t("picker.machine.localHint")}</small></span>
        </button>
        {machines.map((machine) => {
          const reason = remoteMachineDisabledReason(machine);
          const active = resolvedId === machine.id;
          return (
            <button
              data-action-id="picker.machine.remote.select"
              data-machine-id={machine.id}
              key={machine.id}
              type="button"
              className={`llm-machine-option${active ? " active" : ""}`}
              aria-pressed={active}
              aria-label={t("picker.machine.remoteNamed", { name: machine.name })}
              disabled={disabled || reason !== null}
              title={reason ? reasonText(reason, t) : t("picker.machine.remoteHint", { name: machine.name })}
              onClick={() => onSelect(machine.id)}
            >
              <Server size={14} aria-hidden="true" style={{ color: machine.color }} />
              <span>
                <strong>{machine.name}</strong>
                <small>{reason ? reasonText(reason, t) : t("remote.status.connected")}</small>
              </span>
            </button>
          );
        })}
      </div>
    </div>
  );
}
