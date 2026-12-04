import type { Terminal } from "@xterm/xterm";
import { withTerminalInputSafetyReset } from "./terminal-input-safety";

interface ReplayBoundaryState {
  callbacks: Map<string, () => void>;
  nextId: number;
}

const boundaryStates = new WeakMap<Terminal, ReplayBoundaryState>();
const BOUNDARY_PREFIX = "coterm-replay:";

function boundaryState(terminal: Terminal): ReplayBoundaryState {
  const existing = boundaryStates.get(terminal);
  if (existing) return existing;
  const state: ReplayBoundaryState = { callbacks: new Map(), nextId: 0 };
  // Coterm-private OSC 633 subcommand. Untrusted shell output cannot consume a
  // replacement callback with an unrelated ESC c; only the exact per-terminal
  // sequence emitted below clears its own boundary state.
  terminal.parser.registerOscHandler(633, (data) => {
    if (!data.startsWith(BOUNDARY_PREFIX)) return false;
    const callback = state.callbacks.get(data);
    if (!callback) return false;
    state.callbacks.delete(data);
    callback();
    return true;
  });
  boundaryStates.set(terminal, state);
  return state;
}

/**
 * Replace an xterm buffer through the public, ordered write stream. xterm
 * documents that terminal.reset() leaves pending input alive. A private OSC
 * boundary + RIS + the whole authoritative snapshot are ONE write: older input
 * cannot cross the reset, newer input cannot slip between reset and replay, and
 * DOM/marker state resets only at this replacement's exact boundary.
 */
export function replaceTerminalBuffer(terminal: Terminal, data: string, onBoundary: () => void): Promise<void> {
  const state = boundaryState(terminal);
  return new Promise((resolve) => {
    state.nextId += 1;
    const boundary = `${BOUNDARY_PREFIX}${state.nextId}`;
    state.callbacks.set(boundary, onBoundary);
    terminal.write(withTerminalInputSafetyReset(`\x1b]633;${boundary}\x07\x1bc${data}`), resolve);
  });
}
