import type { RemoteApi, RemoteTerminalState } from "@shared/remote";
import { REMOTE_NOT_SUPPORTED } from "@shared/remote";

export type {
  RemoteMachine,
  RemoteMachineAddInput,
  RemoteMachineStatus,
  RemoteTerminalInfo,
  RemoteTerminalState,
} from "@shared/remote";

export function isRemoteNotSupported(error: unknown): boolean {
  return typeof error === "object" && error !== null && "code" in error && error.code === REMOTE_NOT_SUPPORTED;
}

export function remoteTabKey(machineId: string, terminalId: string): string {
  return `remote:${machineId}:${terminalId}`;
}

export interface RemotePaneBinding {
  machineId: string;
  terminalId: string;
  machineName: string;
  color: string;
  state: RemoteTerminalState;
  isDesktop?: boolean;
  onOpenNew: () => void;
}

export function getRemoteApi(): RemoteApi | null {
  if (typeof window === "undefined" || !window.aiTerminal) return null;
  // Desktop and authenticated browser adapters expose the same pane-only
  // RemoteApi. The browser still rejects add/remove/pair locally.
  return window.aiTerminal.remote ?? null;
}

/** Keystrokes are deliberately dropped, never queued, outside a live attach. */
export function canWriteRemoteTerminal(state: RemoteTerminalState): boolean {
  return state === "attached";
}

export async function sendRemoteTerminalInput(
  api: RemoteApi | null,
  machineId: string,
  terminalId: string,
  state: RemoteTerminalState,
  data: string,
): Promise<boolean> {
  if (!api || !canWriteRemoteTerminal(state)) return false;
  await api.write(machineId, terminalId, data);
  return true;
}

/** Adapt the M1 push to the same replace/append pipeline used by local PTYs. */
export function remoteOutputForXterm(
  event: { data: string; reset: boolean },
  revision: number,
): { data: string; replace?: boolean; force?: boolean; revision: number } {
  return event.reset
    ? { data: event.data, replace: true, force: true, revision }
    : { data: event.data, revision };
}
