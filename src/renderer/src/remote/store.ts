import { create } from "zustand";
import {
  getRemoteApi,
  isRemoteNotSupported,
  type RemoteMachine,
  remoteTabKey,
  type RemoteTerminalInfo,
  type RemoteTerminalState,
  type RemoteMachineAddInput,
} from "./model";
import { clearRemoteTerminalOutput, publishRemoteTerminalOutput } from "./output-router";
import { errorText } from "../error-text";

export interface RemoteTerminalTab {
  /** Renderer-only key; never sent to main or confused with a local PTY id. */
  key: string;
  machineId: string;
  terminalId: string;
  title: string;
  machineName: string;
  color: string;
  /** Attached to a work machine desktop app's PTY; the daemon does not own it. */
  desktop: boolean;
  /** Shell reported by the remote daemon; used for remote agent launch quoting. */
  profile?: string;
  cols: number;
  rows: number;
  state: RemoteTerminalState;
  exitCode: number | null;
  startedAt: string;
}

interface RemoteState {
  supported: boolean;
  loading: boolean;
  machines: RemoteMachine[];
  tabs: RemoteTerminalTab[];
  selectedKey: string | null;
  error: string | null;
}

export const useRemoteStore = create<RemoteState>(() => ({
  supported: getRemoteApi() !== null,
  loading: false,
  machines: [],
  tabs: [],
  selectedKey: null,
  error: null,
}));

export { remoteTabKey } from "./model";

export function resetRemoteStore(): void {
  useRemoteStore.setState({
    supported: getRemoteApi() !== null,
    loading: false,
    machines: [],
    tabs: [],
    selectedKey: null,
    error: null,
  });
}

function tabFromInfo(info: RemoteTerminalInfo, machine: RemoteMachine, startedAt = new Date().toISOString()): RemoteTerminalTab {
  return {
    key: remoteTabKey(info.machineId, info.id),
    machineId: info.machineId,
    terminalId: info.id,
    title: info.title || "shell",
    machineName: machine.name,
    color: machine.color,
    desktop: info.desktop,
    ...(info.profile !== undefined ? { profile: info.profile } : {}),
    cols: info.cols,
    rows: info.rows,
    state: "attached",
    exitCode: null,
    startedAt,
  };
}

export async function refreshRemoteMachines(): Promise<void> {
  const api = getRemoteApi();
  if (!api) {
    useRemoteStore.setState({ supported: false, loading: false, machines: [] });
    return;
  }
  useRemoteStore.setState({ supported: true, loading: true, error: null });
  try {
    const machines = await api.listMachines();
    useRemoteStore.setState({ machines, loading: false });
  } catch (error) {
    useRemoteStore.setState({
      supported: !isRemoteNotSupported(error),
      loading: false,
      error: errorText(error),
    });
    throw error;
  }
}

export async function addRemoteMachine(input: RemoteMachineAddInput): Promise<RemoteMachine> {
  const api = getRemoteApi();
  if (!api) throw new Error("Remote machines are not supported on this renderer.");
  const machine = await api.addMachine(input);
  useRemoteStore.setState((state) => ({
    machines: [...state.machines.filter((item) => item.id !== machine.id), machine],
    error: null,
  }));
  return machine;
}

export async function removeRemoteMachine(machineId: string): Promise<void> {
  const api = getRemoteApi();
  if (!api) throw new Error("Remote machines are not supported on this renderer.");
  await api.removeMachine(machineId);
  useRemoteStore.setState((state) => {
    const removedKeys = new Set(state.tabs.filter((tab) => tab.machineId === machineId).map((tab) => tab.key));
    const tabs = state.tabs.filter((tab) => tab.machineId !== machineId);
    return {
      machines: state.machines.filter((machine) => machine.id !== machineId),
      tabs,
      selectedKey: state.selectedKey && removedKeys.has(state.selectedKey)
        ? tabs.at(-1)?.key ?? null
        : state.selectedKey,
    };
  });
}

export async function openRemoteTerminal(
  machineId: string,
  size: { cols: number; rows: number },
): Promise<RemoteTerminalTab> {
  const api = getRemoteApi();
  const machine = useRemoteStore.getState().machines.find((item) => item.id === machineId);
  if (!api || !machine) throw new Error("Remote machine is unavailable.");
  const info = await api.openTerminal(machineId, {
    cols: Math.max(1, Math.round(size.cols)),
    rows: Math.max(1, Math.round(size.rows)),
  });
  const tab = tabFromInfo(info, machine);
  useRemoteStore.setState((state) => ({
    tabs: [...state.tabs.filter((item) => item.key !== tab.key), tab],
    selectedKey: tab.key,
    error: null,
  }));
  try {
    await api.attachTerminal(machineId, info.id);
  } catch {
    updateRemoteTab(tab.key, { state: "detached" });
  }
  return useRemoteStore.getState().tabs.find((item) => item.key === tab.key) ?? tab;
}

export async function attachRemoteDesktopTerminal(
  machineId: string,
  terminalId: string,
  listedInfo?: RemoteTerminalInfo,
): Promise<RemoteTerminalTab> {
  const api = getRemoteApi();
  const machine = useRemoteStore.getState().machines.find((item) => item.id === machineId);
  if (!api || !machine) throw new Error("Remote machine is unavailable.");
  const info = listedInfo?.desktop && listedInfo.id === terminalId && listedInfo.machineId === machineId
    ? listedInfo
    : (await api.listTerminals(machineId)).find((item) => item.id === terminalId && item.machineId === machineId && item.desktop);
  if (!info) throw new Error("Remote desktop terminal is unavailable.");
  const tab = tabFromInfo(info, machine);
  useRemoteStore.setState((state) => ({
    tabs: [...state.tabs.filter((item) => item.key !== tab.key), tab],
    selectedKey: tab.key,
    error: null,
  }));
  try {
    await api.attachTerminal(machineId, info.id);
  } catch {
    updateRemoteTab(tab.key, { state: "detached" });
  }
  return useRemoteStore.getState().tabs.find((item) => item.key === tab.key) ?? tab;
}

export function selectRemoteTerminal(key: string | null): void {
  if (key !== null && !useRemoteStore.getState().tabs.some((tab) => tab.key === key)) return;
  useRemoteStore.setState({ selectedKey: key });
}

export function updateRemoteTab(key: string, patch: Partial<RemoteTerminalTab>): void {
  useRemoteStore.setState((state) => ({
    tabs: state.tabs.map((tab) => tab.key === key ? { ...tab, ...patch } : tab),
  }));
}

/**
 * Fit a daemon-owned remote PTY to the viewer that is showing it (e.g. a
 * phone). Viewers mirror tab.cols/rows 1:1, so the tab only adopts the new
 * grid after the daemon accepted the resize; a full-screen TUI such as Claude
 * Code then draws its bottom-pinned prompt on rows the viewer really shows.
 * Desktop-app PTYs keep the geometry their own app owns.
 */
export async function resizeRemoteTerminalTab(
  key: string,
  size: { cols: number; rows: number },
): Promise<boolean> {
  const tab = useRemoteStore.getState().tabs.find((item) => item.key === key);
  const api = getRemoteApi();
  if (!tab || !api || tab.desktop || tab.state !== "attached") return false;
  const cols = Math.max(1, Math.round(size.cols));
  const rows = Math.max(1, Math.round(size.rows));
  if (tab.cols === cols && tab.rows === rows) return false;
  await api.resize(tab.machineId, tab.terminalId, cols, rows);
  updateRemoteTab(key, { cols, rows });
  return true;
}

export function discardRemoteTerminal(key: string): void {
  useRemoteStore.setState((state) => {
    const index = state.tabs.findIndex((tab) => tab.key === key);
    if (index < 0) return state;
    const tabs = state.tabs.filter((tab) => tab.key !== key);
    let selectedKey = state.selectedKey;
    if (selectedKey === key) {
      selectedKey = tabs[Math.min(index, tabs.length - 1)]?.key ?? null;
    }
    return { tabs, selectedKey };
  });
}

export async function closeRemoteTerminal(key: string): Promise<void> {
  const tab = useRemoteStore.getState().tabs.find((item) => item.key === key);
  if (!tab) return;
  try {
    const api = getRemoteApi();
    if (tab.desktop) await api?.detachTerminal(tab.machineId, tab.terminalId);
    else await api?.closeTerminal(tab.machineId, tab.terminalId);
  } catch {
    // Closing the renderer tab is still valid while the link is down. Desktop
    // PTYs stay with their desktop app; daemon-owned PTYs are reaped normally.
  } finally {
    clearRemoteTerminalOutput(tab.machineId, tab.terminalId);
    discardRemoteTerminal(key);
  }
}

export async function replaceLostRemoteTerminal(
  oldKey: string,
  size: { cols: number; rows: number },
): Promise<void> {
  const oldTab = useRemoteStore.getState().tabs.find((tab) => tab.key === oldKey);
  if (!oldTab || oldTab.desktop) return;
  const next = await openRemoteTerminal(oldTab.machineId, size);
  discardRemoteTerminal(oldKey);
  selectRemoteTerminal(next.key);
}

/** Mirror a hub-opened daemon PTY into every client without selecting it there. */
export function applyRemoteTerminalOpened(info: RemoteTerminalInfo): void {
  const machine = useRemoteStore.getState().machines.find((item) => item.id === info.machineId);
  if (!machine) {
    // A just-added machine can win the race with the initial list RPC.
    void refreshRemoteMachines().then(() => applyRemoteTerminalOpened(info)).catch(() => undefined);
    return;
  }
  const tab = tabFromInfo(info, machine);
  const existing = useRemoteStore.getState().tabs.find((item) => item.key === tab.key);
  if (!existing) {
    useRemoteStore.setState((state) => ({ tabs: [...state.tabs, tab] }));
  }
  // RemoteHub owns one shared attachment per machine/terminal pair. Repeated
  // attach calls are idempotent, so the opener and its mirrors cannot steal the
  // stream from one another.
  const api = getRemoteApi();
  if (!api || info.desktop || existing?.state === "attached") return;
  void api.attachTerminal(info.machineId, info.id).catch(() => {
    updateRemoteTab(tab.key, { state: "detached" });
  });
}

export function applyRemoteTerminalState(event: {
  machineId: string;
  terminalId: string;
  state: RemoteTerminalState;
  exitCode: number | null;
}): void {
  const key = remoteTabKey(event.machineId, event.terminalId);
  updateRemoteTab(key, { state: event.state, exitCode: event.exitCode });
}

export function applyRemoteMachineStatus(machine: RemoteMachine): void {
  const previous = useRemoteStore.getState().machines.find((item) => item.id === machine.id);
  useRemoteStore.setState((state) => ({
    machines: state.machines.some((item) => item.id === machine.id)
      ? state.machines.map((item) => item.id === machine.id ? machine : item)
      : [...state.machines, machine],
    // A transport drop immediately makes all of this machine's panes read-only;
    // the per-terminal attached event will resume each one independently.
    tabs: machine.status === "connected"
      ? state.tabs
      : state.tabs.map((tab) => tab.machineId === machine.id && tab.state === "attached"
        ? { ...tab, state: "detached" }
        : tab),
  }));
  if (machine.status !== "connected" || previous?.status === "connected") return;
  const api = getRemoteApi();
  if (!api) return;
  const tabs = useRemoteStore.getState().tabs.filter((tab) => tab.machineId === machine.id && tab.state !== "exited" && tab.state !== "lost");
  for (const tab of tabs) {
    void api.attachTerminal(tab.machineId, tab.terminalId).catch(() => {
      updateRemoteTab(tab.key, { state: "detached" });
    });
  }
}

/** One renderer-wide subscription set; individual xterms own output过滤. */
export function startRemoteRuntime(): () => void {
  const api = getRemoteApi();
  if (!api) {
    useRemoteStore.setState({ supported: false });
    return () => undefined;
  }
  useRemoteStore.setState({ supported: true });
  void refreshRemoteMachines().catch(() => undefined);
  try {
    const offMachine = api.onMachineStatus(applyRemoteMachineStatus);
    const offOutput = api.onTerminalOutput(publishRemoteTerminalOutput);
    const offState = api.onTerminalState(applyRemoteTerminalState);
    const offOpened = api.onTerminalOpened(applyRemoteTerminalOpened);
    const rehydrate = (): void => { void refreshRemoteMachines().catch(() => undefined); };
    window.addEventListener?.("coterm:rehydrate", rehydrate);
    return () => {
      offMachine();
      offOutput();
      offState();
      offOpened();
      window.removeEventListener?.("coterm:rehydrate", rehydrate);
    };
  } catch (error) {
    if (!isRemoteNotSupported(error)) throw error;
    useRemoteStore.setState({ supported: false, loading: false });
    return () => undefined;
  }
}
