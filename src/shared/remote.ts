export type RemoteMachineStatus = "connected" | "connecting" | "offline";

export interface RemoteMachine {
  id: string;
  name: string;
  sshAlias: string;
  remotePort: number;
  color: string;
  status: RemoteMachineStatus;
  lastError: string | null;
}

export interface RemoteTerminalInfo {
  id: string;
  machineId: string;
  title: string;
  desktop: boolean;
  profile?: string;
  alive: boolean;
  cols: number;
  rows: number;
  cwd?: string;
  agentProfile?: string | null;
  ptyState?: string;
  screenRuleId?: string | null;
}

export type RemoteTerminalState = "attached" | "detached" | "exited" | "lost";

export interface RemoteMachineAddInput {
  name: string;
  sshAlias: string;
  remotePort?: number;
  code: string;
}

export interface RemoteHostTunnel {
  remotePort: number;
  daemonPort: number;
  phase: "connecting" | "running" | "restarting" | "stopped";
  pid: number | null;
  consecutiveFailures: number;
  retryInSeconds: number | null;
  lastError: string | null;
}

export interface RemoteHostStatus {
  enabled: boolean;
  running: boolean;
  sshAlias: string | null;
  reversePort: number | null;
  daemonId: string | null;
  reverseTunnel: RemoteHostTunnel | null;
  lastError: string | null;
}

export interface RemoteHostPairing {
  code: string;
  expiresAt: number;
}

export interface RemoteTerminalOutput {
  machineId: string;
  terminalId: string;
  data: string;
  reset: boolean;
}

export interface RemoteTerminalStateEvent {
  machineId: string;
  terminalId: string;
  state: RemoteTerminalState;
  exitCode: number | null;
  message: string | null;
}

export interface RemoteApi {
  listMachines(): Promise<RemoteMachine[]>;
  addMachine(input: RemoteMachineAddInput): Promise<RemoteMachine>;
  removeMachine(machineId: string): Promise<void>;
  listTerminals(machineId: string): Promise<RemoteTerminalInfo[]>;
  openTerminal(machineId: string, size: { cols: number; rows: number }): Promise<RemoteTerminalInfo>;
  attachTerminal(machineId: string, terminalId: string): Promise<void>;
  detachTerminal(machineId: string, terminalId: string): Promise<void>;
  write(machineId: string, terminalId: string, data: string): Promise<void>;
  resize(machineId: string, terminalId: string, cols: number, rows: number): Promise<void>;
  closeTerminal(machineId: string, terminalId: string): Promise<void>;
  hostStatus(): Promise<RemoteHostStatus>;
  startHost(input: { sshAlias: string; reversePort: number }): Promise<RemoteHostStatus>;
  stopHost(): Promise<RemoteHostStatus>;
  pairHost(): Promise<RemoteHostPairing>;
  onMachineStatus(callback: (machine: RemoteMachine) => void): () => void;
  onTerminalOutput(callback: (event: RemoteTerminalOutput) => void): () => void;
  onTerminalState(callback: (event: RemoteTerminalStateEvent) => void): () => void;
  /** Announced by the shared hub so desktop and phone mirror one daemon PTY. */
  onTerminalOpened(callback: (terminal: RemoteTerminalInfo) => void): () => void;
}

export const REMOTE_NOT_SUPPORTED = "REMOTE_NOT_SUPPORTED" as const;

export class RemoteNotSupportedError extends Error {
  readonly code = REMOTE_NOT_SUPPORTED;

  constructor() {
    super("Remote machines are not supported in this client.");
    this.name = "RemoteNotSupportedError";
  }
}

/** Preload parity and dev surfaces have no remote backend in M1. */
export function createUnsupportedRemoteApi(): RemoteApi {
  const reject = (): Promise<never> => Promise.reject(new RemoteNotSupportedError());
  const fail = (): never => {
    throw new RemoteNotSupportedError();
  };

  return {
    listMachines: reject,
    addMachine: reject,
    removeMachine: reject,
    listTerminals: reject,
    openTerminal: reject,
    attachTerminal: reject,
    detachTerminal: reject,
    write: reject,
    resize: reject,
    closeTerminal: reject,
    hostStatus: reject,
    startHost: reject,
    stopHost: reject,
    pairHost: reject,
    onMachineStatus: fail,
    onTerminalOutput: fail,
    onTerminalState: fail,
    onTerminalOpened: fail,
  };
}
