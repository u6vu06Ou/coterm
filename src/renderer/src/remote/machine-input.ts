import type { MessageKey } from "../i18n";

export const REMOTE_CODE_ALPHABET = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
export const DEFAULT_REMOTE_PORT = 18420;
export const DEFAULT_REVERSE_PORT = 18421;

export interface RemoteMachineDraft {
  name: string;
  sshAlias: string;
  remotePort: string;
  code: string;
}

export const EMPTY_REMOTE_MACHINE_DRAFT: RemoteMachineDraft = {
  name: "",
  sshAlias: "",
  remotePort: "",
  code: "",
};

/** Uppercase pasted/typed codes without hiding ambiguous characters: those
 * stay visible so validation can explain 0/O/1/I instead of silently changing
 * the secret the user intended to enter. */
export function formatRemotePairingCode(value: string): string {
  return value.toUpperCase().replace(/[^A-Z0-9]/g, "").slice(0, 8);
}

export type RemoteMachineValidationKey =
  | "remote.add.error.name"
  | "remote.add.error.alias"
  | "remote.add.error.codeLength"
  | "remote.add.error.codeAlphabet"
  | "remote.add.error.port";

export function validateRemoteMachineDraft(draft: RemoteMachineDraft): RemoteMachineValidationKey | null {
  if (!draft.name.trim()) return "remote.add.error.name";
  if (!draft.sshAlias.trim()) return "remote.add.error.alias";
  const code = formatRemotePairingCode(draft.code);
  if (code.length !== 8) return "remote.add.error.codeLength";
  if ([...code].some((char) => !REMOTE_CODE_ALPHABET.includes(char))) return "remote.add.error.codeAlphabet";
  const port = Number(draft.remotePort || DEFAULT_REMOTE_PORT);
  if (!Number.isInteger(port) || port < 18000 || port > 18999 || [8787, 4003, 7681, 8799, 8800].includes(port)) {
    return "remote.add.error.port";
  }
  return null;
}

export function remoteMachineInput(draft: RemoteMachineDraft): {
  name: string;
  sshAlias: string;
  remotePort: number;
  code: string;
} {
  return {
    name: draft.name.trim(),
    sshAlias: draft.sshAlias.trim(),
    remotePort: Number(draft.remotePort || DEFAULT_REMOTE_PORT),
    code: formatRemotePairingCode(draft.code),
  };
}

export function remoteDialogErrorKey(
  validation: RemoteMachineValidationKey | null,
): MessageKey | null {
  return validation;
}

/** Reuse the visible pane's measured character grid. The fallback only covers
 * the first remote tab when no local xterm exists to measure. */
export function measureRemotePaneSize(): { cols: number; rows: number } {
  if (typeof document === "undefined") return { cols: 120, rows: 32 };
  const host = document.querySelector<HTMLElement>(
    ".workspace-shell .xterm-pane-frame.active .xterm-host, .workspace-shell .xterm-host",
  );
  if (!host) return { cols: 120, rows: 32 };
  const row = host.querySelector<HTMLElement>(".xterm-rows > div");
  const rowHeight = row?.getBoundingClientRect().height ?? 0;
  const probe = host.querySelector<HTMLElement>(".xterm-rows > div > span");
  const cellWidth = probe?.getBoundingClientRect().width ?? 0;
  // The DOM renderer's fractional fallback is only used when no measured cell
  // is available (e.g. WebGL has no per-row DOM text nodes).
  const fontSize = Number.parseFloat(getComputedStyle(host).fontSize) || 16;
  const width = cellWidth > 0 ? cellWidth : fontSize * 0.6;
  const height = rowHeight > 0 ? rowHeight : fontSize * 1.15;
  return {
    cols: Math.max(20, Math.min(1000, Math.floor((host.clientWidth || width * 120) / width))),
    rows: Math.max(4, Math.min(1000, Math.floor((host.clientHeight || height * 32) / height))),
  };
}
