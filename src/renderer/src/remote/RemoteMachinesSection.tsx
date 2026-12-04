import { Laptop, LoaderCircle, Monitor, Plus, RefreshCw, Server, Trash2, X } from "lucide-react";
import { useCallback, useEffect, useState } from "react";
import { createPortal } from "react-dom";
import { useI18n } from "../i18n";
import { getRemoteApi, type RemoteMachine, type RemoteTerminalInfo } from "./model";
import {
  EMPTY_REMOTE_MACHINE_DRAFT,
  formatRemotePairingCode,
  remoteMachineInput,
  validateRemoteMachineDraft,
  type RemoteMachineDraft,
} from "./machine-input";
import {
  addRemoteMachine,
  attachRemoteDesktopTerminal,
  removeRemoteMachine,
  useRemoteStore,
} from "./store";
import { RemoteHostDialog } from "./RemoteHostDialog";
import { errorText } from "../error-text";
import { useAppStore } from "../store/app-store";

function RemoteDialog({ children }: { children: React.ReactNode }): React.JSX.Element {
  return typeof document === "undefined" ? <>{children}</> : createPortal(children, document.body);
}

async function listDesktopTerminals(machineId: string): Promise<RemoteTerminalInfo[]> {
  const api = getRemoteApi();
  if (!api) throw new Error("Remote machines are not supported on this renderer.");
  const listed = await api.listTerminals(machineId);
  return listed.filter((info) => info.desktop && info.machineId === machineId);
}

export function RemoteMachinesSection(): React.JSX.Element | null {
  const { t } = useI18n();
  const supported = useRemoteStore((state) => state.supported);
  const loading = useRemoteStore((state) => state.loading);
  const machines = useRemoteStore((state) => state.machines);
  const loadError = useRemoteStore((state) => state.error);
  const [addOpen, setAddOpen] = useState(false);
  const [hostOpen, setHostOpen] = useState(false);
  const [removeTarget, setRemoveTarget] = useState<RemoteMachine | null>(null);
  const [desktopMachine, setDesktopMachine] = useState<RemoteMachine | null>(null);
  const setPickerState = useAppStore((state) => state.setPickerState);
  const isBrowser = window.aiTerminal.isBrowser === true;

  if (!supported) return null;

  const openMachineTerminal = (machineId: string): void => {
    // The per-machine + uses the exact local project + dialog and agentOptions.
    // Supplying only machineId fixes the target; no local project or PTY exists.
    setPickerState({ paneId: "", machineId });
  };

  return (
    <section className="remote-machines" aria-label={t("remote.section")}>
      <div className="section-label remote-machines-heading">
        <span><Server size={12} aria-hidden="true" />{t("remote.section")}</span>
        {!isBrowser && (
        <div className="remote-machine-actions">
          <button
            data-action-id="remote.host.open"
            type="button"
            className="icon-button"
            title={t("remote.host.title")}
            aria-label={t("remote.host.title")}
            onClick={() => setHostOpen(true)}
          >
            <Laptop size={14} />
          </button>
          <button
            data-action-id="remote.machine.add.open"
            type="button"
            className="icon-button"
            title={t("remote.add.title")}
            aria-label={t("remote.add.title")}
            onClick={() => setAddOpen(true)}
          >
            <Plus size={15} />
          </button>
        </div>
        )}
      </div>
      <div className="remote-machine-list">
        {loading && machines.length === 0 && (
          <p className="remote-machine-empty" role="status"><LoaderCircle size={12} className="spin" />{t("remote.loading")}</p>
        )}
        {!loading && machines.length === 0 && (
          <p className="remote-machine-empty">{t("remote.empty")}</p>
        )}
        {machines.map((machine) => (
          <div
            className="remote-machine-row"
            key={machine.id}
            data-machine-id={machine.id}
            data-status={machine.status}
            style={{ "--remote-machine-color": machine.color } as React.CSSProperties}
          >
            <span
              className={`remote-machine-status ${machine.status}`}
              title={machine.status === "offline"
                ? machine.lastError ?? t("remote.status.offline")
                : t(`remote.status.${machine.status}`)}
              aria-label={t(`remote.status.${machine.status}`)}
            />
            <span className="remote-machine-color" title={machine.color} aria-hidden="true" />
            <span className="remote-machine-copy" title={`${machine.name} · ${machine.sshAlias}`}>
              <strong>{machine.name}</strong>
              <small>{isBrowser
                ? t(`remote.status.${machine.status}`)
                : machine.sshAlias}</small>
              {isBrowser && machine.lastError && <small className="remote-machine-reason">{machine.lastError}</small>}
            </span>
            <button
              data-action-id="remote.machine.terminal.open"
              type="button"
              className="icon-button remote-machine-open"
              title={machine.status === "connected" ? t("remote.machine.open") : machine.lastError ?? t(`remote.status.${machine.status}`)}
              aria-label={t("remote.machine.openNamed", { name: machine.name })}
              disabled={machine.status !== "connected"}
              onClick={() => openMachineTerminal(machine.id)}
            >
              <Plus size={13} />
            </button>
            {!isBrowser && (
            <button
              data-action-id="remote.machine.desktop.open"
              type="button"
              className="icon-button remote-machine-desktop-open"
              title={t("remote.machine.desktop.open")}
              aria-label={t("remote.machine.desktop.openNamed", { name: machine.name })}
              onClick={() => setDesktopMachine(machine)}
            >
              <Monitor size={13} />
            </button>
            )}
            {!isBrowser && (
            <button
              data-action-id="remote.machine.remove.open"
              type="button"
              className="icon-button remote-machine-remove"
              title={t("remote.machine.remove")}
              aria-label={t("remote.machine.removeNamed", { name: machine.name })}
              onClick={() => setRemoveTarget(machine)}
            >
              <Trash2 size={13} />
            </button>
            )}
          </div>
        ))}
        {loadError && <p className="remote-machine-error" role="alert">{loadError}</p>}
      </div>
      {hostOpen && <RemoteHostDialog onClose={() => setHostOpen(false)} />}
      {desktopMachine && <RemoteDesktopSessionsDialog machine={desktopMachine} onClose={() => setDesktopMachine(null)} />}
      {addOpen && <AddMachineDialog onClose={() => setAddOpen(false)} />}
      {removeTarget && (
        <RemoveMachineDialog
          machine={removeTarget}
          onClose={() => setRemoveTarget(null)}
        />
      )}
    </section>
  );
}

export function RemoteDesktopSessionRow({ info, attaching, disabled, onAttach }: {
  info: RemoteTerminalInfo;
  attaching: boolean;
  disabled: boolean;
  onAttach: (info: RemoteTerminalInfo) => void;
}): React.JSX.Element {
  const { t } = useI18n();
  const title = info.title || "shell";
  return (
    <li className="remote-desktop-session" data-terminal-id={info.id}>
      <div className="remote-desktop-session-copy">
        <strong>{title}</strong>
        <code>{info.id}</code>
        <span>{info.profile ?? t("remote.desktop.noProfile")} · {info.alive ? info.ptyState ?? t("remote.desktop.alive") : t("remote.desktop.exited")}</span>
        {info.cwd && <span className="remote-desktop-session-cwd" title={info.cwd}>{info.cwd}</span>}
      </div>
      <button
        data-action-id="remote.desktop.terminal.attach"
        type="button"
        disabled={disabled}
        aria-label={t("remote.desktop.attachNamed", { title })}
        onClick={() => onAttach(info)}
      >
        {attaching ? t("remote.desktop.attaching") : t("remote.desktop.attach")}
      </button>
    </li>
  );
}

export function RemoteDesktopSessionsDialog({ machine, onClose }: {
  machine: RemoteMachine;
  onClose: () => void;
}): React.JSX.Element {
  const { t } = useI18n();
  const [terminals, setTerminals] = useState<RemoteTerminalInfo[]>([]);
  const [loading, setLoading] = useState(true);
  const [attachingId, setAttachingId] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const refresh = useCallback(async (): Promise<void> => {
    setLoading(true);
    setError(null);
    try {
      setTerminals(await listDesktopTerminals(machine.id));
    } catch (reason) {
      setError(errorText(reason));
    } finally {
      setLoading(false);
    }
  }, [machine.id]);

  useEffect(() => {
    let cancelled = false;
    void listDesktopTerminals(machine.id)
      .then((listed) => {
        if (!cancelled) setTerminals(listed);
      })
      .catch((reason: unknown) => {
        if (!cancelled) setError(errorText(reason));
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => { cancelled = true; };
  }, [machine.id]);

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent): void => {
      if (event.key === "Escape" && attachingId === null) onClose();
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, [attachingId, onClose]);

  const attach = async (info: RemoteTerminalInfo): Promise<void> => {
    if (attachingId !== null) return;
    setAttachingId(info.id);
    setError(null);
    try {
      await attachRemoteDesktopTerminal(machine.id, info.id, info);
      onClose();
    } catch (reason) {
      setError(errorText(reason));
      setAttachingId(null);
    }
  };

  return (
    <RemoteDialog>
      <div data-action-id="remote.desktop.backdrop.dismiss" className="wizard-backdrop remote-dialog-backdrop" onClick={() => { if (attachingId === null) onClose(); }}>
        <section
          data-action-id="remote.desktop.dialog.consume"
          className="remote-dialog remote-desktop-dialog"
          role="dialog"
          aria-modal="true"
          aria-label={t("remote.desktop.title", { name: machine.name })}
          onClick={(event) => event.stopPropagation()}
        >
          <header>
            <strong>{t("remote.desktop.title", { name: machine.name })}</strong>
            <div className="remote-machine-actions">
              <button
                data-action-id="remote.desktop.refresh"
                type="button"
                className="icon-button"
                title={t("remote.desktop.refresh")}
                aria-label={t("remote.desktop.refresh")}
                disabled={loading || attachingId !== null}
                onClick={() => void refresh()}
              >
                <RefreshCw size={15} className={loading ? "spin" : undefined} />
              </button>
              <button data-action-id="remote.desktop.close" type="button" className="icon-button" aria-label={t("common.close")} disabled={attachingId !== null} onClick={onClose}><X size={16} /></button>
            </div>
          </header>
          <p className="remote-dialog-intro">{t("remote.desktop.intro")}</p>
          {loading && <p className="remote-dialog-progress" role="status"><LoaderCircle size={14} className="spin" />{t("remote.desktop.loading")}</p>}
          {!loading && terminals.length === 0 && <p className="remote-dialog-intro">{t("remote.desktop.empty")}</p>}
          {!loading && terminals.length > 0 && (
            <ul className="remote-desktop-session-list">
              {terminals.map((info) => (
                <RemoteDesktopSessionRow
                  key={info.id}
                  info={info}
                  attaching={attachingId === info.id}
                  disabled={attachingId !== null}
                  onAttach={(selected) => void attach(selected)}
                />
              ))}
            </ul>
          )}
          {error && <p className="remote-dialog-error" role="alert">{error}</p>}
        </section>
      </div>
    </RemoteDialog>
  );
}

export function AddMachineDialog({ onClose }: { onClose: () => void }): React.JSX.Element {
  const { t } = useI18n();
  const [draft, setDraft] = useState<RemoteMachineDraft>({ ...EMPTY_REMOTE_MACHINE_DRAFT });
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent): void => {
      if (event.key === "Escape" && !busy) onClose();
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, [busy, onClose]);

  const submit = async (event: React.FormEvent): Promise<void> => {
    event.preventDefault();
    if (busy) return;
    const validation = validateRemoteMachineDraft(draft);
    if (validation) {
      setError(t(validation));
      return;
    }
    setBusy(true);
    setError(null);
    try {
      await addRemoteMachine(remoteMachineInput(draft));
      onClose();
    } catch (reason) {
      setError(errorText(reason));
      setBusy(false);
    }
  };

  return (
    <RemoteDialog>
      <div data-action-id="remote.add.backdrop.dismiss" className="wizard-backdrop remote-dialog-backdrop" onClick={() => { if (!busy) onClose(); }}>
        <form
          data-action-id="remote.add.dialog.consume"
          className="remote-dialog"
          role="dialog"
          aria-modal="true"
          aria-label={t("remote.add.title")}
          onClick={(event) => event.stopPropagation()}
          onSubmit={(event) => void submit(event)}
        >
          <header>
            <strong>{t("remote.add.title")}</strong>
            <button data-action-id="remote.add.close" type="button" className="icon-button" aria-label={t("common.close")} disabled={busy} onClick={onClose}><X size={16} /></button>
          </header>
          <p className="remote-dialog-intro">{t("remote.add.intro")}</p>
          <label className="remote-field">
            <span>{t("remote.add.name")}</span>
            <input data-action-id="remote.add.name" autoFocus required value={draft.name} onChange={(event) => setDraft({ ...draft, name: event.target.value })} />
          </label>
          <label className="remote-field">
            <span>{t("remote.add.alias")}</span>
            <input data-action-id="remote.add.alias" required placeholder="my-server" value={draft.sshAlias} onChange={(event) => setDraft({ ...draft, sshAlias: event.target.value })} />
            <small>{t("remote.add.aliasHelp")}</small>
          </label>
          <label className="remote-field">
            <span>{t("remote.add.port")}</span>
            <input data-action-id="remote.add.port" type="number" min={18000} max={18999} placeholder="18420" value={draft.remotePort} onChange={(event) => setDraft({ ...draft, remotePort: event.target.value })} />
          </label>
          <label className="remote-field">
            <span>{t("remote.add.code")}</span>
            <input
              data-action-id="remote.add.code"
              className="remote-code-input"
              autoCapitalize="characters"
              autoComplete="off"
              spellCheck={false}
              maxLength={8}
              placeholder="ABCD2345"
              value={draft.code}
              onChange={(event) => setDraft({ ...draft, code: formatRemotePairingCode(event.target.value) })}
            />
            <small>{t("remote.add.codeHelp")}</small>
          </label>
          {busy && <p className="remote-dialog-progress" role="status"><LoaderCircle size={14} className="spin" />{t("remote.add.progress")}</p>}
          {error && <p className="remote-dialog-error" role="alert">{error}</p>}
          <footer>
            <button data-action-id="remote.add.cancel" type="button" disabled={busy} onClick={onClose}>{t("remote.add.cancel")}</button>
            <button data-action-id="remote.add.submit" type="submit" className="primary" disabled={busy}>{busy ? t("remote.add.progress") : t("remote.add.submit")}</button>
          </footer>
        </form>
      </div>
    </RemoteDialog>
  );
}

export function RemoveMachineDialog({ machine, onClose }: {
  machine: RemoteMachine;
  onClose: () => void;
}): React.JSX.Element {
  const { t } = useI18n();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const remove = async (): Promise<void> => {
    if (busy) return;
    setBusy(true);
    setError(null);
    try {
      await removeRemoteMachine(machine.id);
      onClose();
    } catch (reason) {
      setError(errorText(reason));
      setBusy(false);
    }
  };

  return (
    <RemoteDialog>
      <div data-action-id="remote.remove.backdrop.dismiss" className="wizard-backdrop remote-dialog-backdrop" onClick={() => { if (!busy) onClose(); }}>
        <section data-action-id="remote.remove.dialog.consume" className="remote-dialog remote-remove-dialog" role="alertdialog" aria-modal="true" aria-label={t("remote.remove.title")} onClick={(event) => event.stopPropagation()}>
          <header><strong>{t("remote.remove.title")}</strong></header>
          <p>{t("remote.remove.confirm", { name: machine.name })}</p>
          <p className="remote-dialog-warning">{t("remote.remove.revoke")}</p>
          {error && <p className="remote-dialog-error" role="alert">{error}</p>}
          <footer>
            <button data-action-id="remote.remove.cancel" type="button" disabled={busy} onClick={onClose}>{t("remote.add.cancel")}</button>
            <button data-action-id="remote.remove.confirm" type="button" className="danger" disabled={busy} onClick={() => void remove()}>{busy ? t("remote.remove.progress") : t("remote.remove.confirmButton")}</button>
          </footer>
        </section>
      </div>
    </RemoteDialog>
  );
}
