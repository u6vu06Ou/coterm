import type { RemoteTerminalOutput } from "@shared/remote";
import { remoteTabKey } from "./model";

type OutputListener = (event: RemoteTerminalOutput) => void;

const listeners = new Map<string, Set<OutputListener>>();
// Readiness observers watch the same stream without draining the pre-xterm
// recovery queue. Otherwise an agent-launch waiter could consume the shell's
// first prompt before TerminalWorkspace mounts and that text would disappear.
const observers = new Map<string, Set<OutputListener>>();
const pending = new Map<string, RemoteTerminalOutput[]>();
// Covers the daemon's 250K recovery scrollback plus a little VT overhead.
const MAX_PENDING_CHARS = 300_000;

/** Runtime receives the machine-wide event before React has mounted the new
 * pane. Hold only unattached-output (never keystrokes), then drain it into the
 * xterm subscription in original seq order. A newer snapshot supersedes all
 * earlier bytes for that terminal. */
export function publishRemoteTerminalOutput(event: RemoteTerminalOutput): void {
  const key = remoteTabKey(event.machineId, event.terminalId);
  const streamObservers = observers.get(key);
  if (streamObservers) {
    for (const observer of streamObservers) observer(event);
  }
  const targets = listeners.get(key);
  if (targets && targets.size > 0) {
    for (const listener of targets) listener(event);
    return;
  }
  if (event.reset) pending.set(key, []);
  const queue = pending.get(key) ?? [];
  queue.push(event);
  let size = queue.reduce((total, item) => total + item.data.length, 0);
  while (queue.length > 1 && size > MAX_PENDING_CHARS) {
    // Preserve an authoritative snapshot base. Extreme pre-mount floods shed
    // ordinary chunks (never input); manual refresh always requests a new one.
    const dropIndex = queue[0]?.reset ? 1 : 0;
    const [dropped] = queue.splice(dropIndex, 1);
    size -= dropped?.data.length ?? 0;
  }
  if (size > MAX_PENDING_CHARS && queue.length === 1 && !queue[0]?.reset) {
    // No snapshot boundary is available. Keep the newest contiguous data;
    // attach can still be manually refreshed if an extreme pre-mount flood hit.
    queue[0] = { ...queue[0]!, data: queue[0]!.data.slice(-MAX_PENDING_CHARS) };
  }
  pending.set(key, queue);
}

/** Watch live and retained output without taking ownership of the xterm replay
 * queue. Used by remote agent readiness waits before the pane is selected. */
export function observeRemoteTerminalOutput(
  machineId: string,
  terminalId: string,
  listener: OutputListener,
): () => void {
  const key = remoteTabKey(machineId, terminalId);
  const targets = observers.get(key) ?? new Set<OutputListener>();
  targets.add(listener);
  observers.set(key, targets);
  const queue = pending.get(key);
  if (queue) {
    for (const event of queue) listener(event);
  }
  return () => {
    const current = observers.get(key);
    current?.delete(listener);
    if (current?.size === 0) observers.delete(key);
  };
}

export function subscribeRemoteTerminalOutput(
  machineId: string,
  terminalId: string,
  listener: OutputListener,
): () => void {
  const key = remoteTabKey(machineId, terminalId);
  const targets = listeners.get(key) ?? new Set<OutputListener>();
  targets.add(listener);
  listeners.set(key, targets);
  const queue = pending.get(key);
  pending.delete(key);
  if (queue) {
    // Publish after registration so output arriving synchronously during drain
    // cannot overtake an older queued frame.
    for (const event of queue) listener(event);
  }
  return () => {
    const current = listeners.get(key);
    current?.delete(listener);
    if (current?.size === 0) listeners.delete(key);
  };
}

export function clearRemoteTerminalOutput(machineId: string, terminalId: string): void {
  pending.delete(remoteTabKey(machineId, terminalId));
}
