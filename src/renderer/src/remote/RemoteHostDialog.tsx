import { LoaderCircle, X } from "lucide-react";
import { useEffect, useState } from "react";
import { createPortal } from "react-dom";
import type { RemoteHostStatus } from "@shared/remote";
import { useI18n } from "../i18n";
import { errorText } from "../error-text";
import { DEFAULT_REVERSE_PORT } from "./machine-input";

export function RemoteHostDialog({ onClose }: { onClose: () => void }): React.JSX.Element {
  const { t } = useI18n();
  const [status, setStatus] = useState<RemoteHostStatus | null>(null);
  const [sshAlias, setSshAlias] = useState("");
  const [reversePort, setReversePort] = useState("");
  const [code, setCode] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let active = true;
    const refresh = async (): Promise<void> => {
      try {
        const next = await window.aiTerminal.remote.hostStatus();
        if (!active) return;
        setStatus(next);
        if (next.sshAlias) setSshAlias(next.sshAlias);
        if (next.reversePort) setReversePort(String(next.reversePort));
      } catch {
        // The next poll retries quietly; starting/pairing still shows any real error.
      }
    };
    void refresh();
    const timer = window.setInterval(() => void refresh(), 2000);
    return () => { active = false; window.clearInterval(timer); };
  }, []);

  const start = async (): Promise<void> => {
    if (busy) return;
    setBusy(true);
    setError(null);
    setCode(null);
    try {
      const port = reversePort.trim() ? Number(reversePort) : DEFAULT_REVERSE_PORT;
      const next = await window.aiTerminal.remote.startHost({ sshAlias: sshAlias.trim(), reversePort: port });
      setStatus(next);
      const pairing = await window.aiTerminal.remote.pairHost();
      setCode(pairing.code);
    } catch (reason) {
      setError(errorText(reason));
    } finally {
      setBusy(false);
    }
  };

  const pair = async (): Promise<void> => {
    if (busy) return;
    setBusy(true);
    setError(null);
    setCode(null);
    try {
      const pairing = await window.aiTerminal.remote.pairHost();
      setCode(pairing.code);
    } catch (reason) {
      setError(errorText(reason));
    } finally {
      setBusy(false);
    }
  };

  const stop = async (): Promise<void> => {
    if (busy) return;
    setBusy(true);
    setError(null);
    setCode(null);
    try {
      setStatus(await window.aiTerminal.remote.stopHost());
    } catch (reason) {
      setError(errorText(reason));
    } finally {
      setBusy(false);
    }
  };

  const dialog = (
    <div data-action-id="remote.host.backdrop.dismiss" className="wizard-backdrop remote-dialog-backdrop" onClick={() => { if (!busy) onClose(); }}>
      <section data-action-id="remote.host.dialog.consume" className="remote-dialog remote-host-dialog" role="dialog" aria-modal="true" aria-label={t("remote.host.title")} onClick={(event) => event.stopPropagation()}>
        <header>
          <strong>{t("remote.host.title")}</strong>
          <button data-action-id="remote.host.close" type="button" className="icon-button" disabled={busy} aria-label={t("remote.add.cancel")} onClick={onClose}><X size={16} /></button>
        </header>
        <p>{t("remote.host.help")}</p>
        <label className="remote-field">
          <span>{t("remote.host.alias")}</span>
          <input data-action-id="remote.host.alias" value={sshAlias} disabled={busy || status?.running === true} onChange={(event) => setSshAlias(event.target.value)} placeholder="my-server" />
          <small>{t("remote.host.aliasHelp")}</small>
        </label>
        <label className="remote-field">
          <span>{t("remote.host.port")}</span>
          <input data-action-id="remote.host.port" type="number" min={18000} max={18999} placeholder={String(DEFAULT_REVERSE_PORT)} value={reversePort} disabled={busy || status?.running === true} onChange={(event) => setReversePort(event.target.value)} />
        </label>
        {status?.running && (
          <p className="remote-dialog-progress" role="status">
            {t("remote.host.running", { phase: status.reverseTunnel?.phase ?? "connecting", port: status.reversePort ?? (reversePort.trim() || DEFAULT_REVERSE_PORT) })}
          </p>
        )}
        {status?.lastError && <p className="remote-dialog-error" role="alert">{status.lastError}</p>}
        {code && (
          <div className="remote-host-pairing" role="status">
            <span>{t("remote.host.codeHelp")}</span>
            <strong data-action-id="remote.host.code">{code}</strong>
          </div>
        )}
        {error && <p className="remote-dialog-error" role="alert">{error}</p>}
        <footer>
          {status?.running && <button data-action-id="remote.host.pair" type="button" disabled={busy} onClick={() => void pair()}>{t("remote.host.pair")}</button>}
          {status?.running && <button data-action-id="remote.host.stop" type="button" disabled={busy} onClick={() => void stop()}>{t("remote.host.stop")}</button>}
          <button data-action-id="remote.host.start" type="button" className="primary" disabled={busy || !sshAlias.trim() || status?.running === true} onClick={() => void start()}>
            {busy ? <LoaderCircle size={14} className="spin" /> : null}{t("remote.host.start")}
          </button>
        </footer>
      </section>
    </div>
  );
  return typeof document === "undefined" ? dialog : createPortal(dialog, document.body);
}
