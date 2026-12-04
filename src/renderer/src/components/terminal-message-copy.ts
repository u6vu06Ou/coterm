import { cleanTerminalCopy } from "@shared/value";
import { cellAccurateRangeText } from "./terminal-copy";
import type { TerminalTurnSnapshot } from "./terminal-turn-rail";
import type { Terminal } from "@xterm/xterm";

/**
 * Copy one normal-buffer turn from its OSC/Enter marker through the next turn,
 * next prompt, or current buffer end. Cell reads preserve wide glyphs and join
 * soft wraps; the shared U1 pass removes row padding and outer blank lines.
 */
export function terminalTurnCopyText(terminal: Terminal, turn: TerminalTurnSnapshot): string {
  if (terminal.buffer.active.type !== "normal" || !turn.copyable) return "";
  if (!Number.isInteger(turn.copyLine) || !Number.isInteger(turn.copyColumn) ||
      !Number.isInteger(turn.endLine) || !Number.isInteger(turn.endColumn) ||
      turn.copyLine < 0 || turn.copyColumn < 0 || turn.endColumn < 0) return "";
  return cleanTerminalCopy(cellAccurateRangeText(terminal, {
    start: { x: turn.copyColumn, y: turn.copyLine },
    end: { x: turn.endColumn, y: turn.endLine },
  }));
}
