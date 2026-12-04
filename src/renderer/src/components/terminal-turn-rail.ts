import type { IDisposable, IMarker, Terminal } from "@xterm/xterm";
import { cleanReadingCopy } from "@shared/value";
import { terminalTurnCopyText } from "./terminal-message-copy";
import { copyTextToClipboard } from "./terminal-reader/clipboard";
import { clamp01 } from "./terminal-reader/terminal-reader-turns";

export interface TerminalTurnSnapshot {
  id: number;
  line: number;
  /** Prompt-aware cell range; rail line/preview still follow the echoed C row. */
  copyLine: number;
  copyColumn: number;
  /** Exclusive copy boundary: the next turn, the next prompt, or buffer end. */
  endLine: number;
  endColumn: number;
  /** Whether a following turn/prompt closed this block; live blocks end at the cursor. */
  closed: boolean;
  /** Live turns end at the click-time cursor; uncertain/alt-tainted ranges are disabled. */
  copyable: boolean;
  preview: string;
  source: "enter" | "osc";
}

export interface TerminalTurnTracker {
  /** Weaker fallback used only for a direct human Enter in the normal buffer. */
  markSubmitted(): void;
  snapshot(): TerminalTurnSnapshot[];
  /** Drop markers before xterm.reset(); replayed OSC C records recreate them. */
  reset(): void;
  dispose(): void;
}

export interface TerminalTurnRailController {
  markSubmitted(): void;
  reset(): void;
  dispose(): void;
}

interface TurnBoundary {
  marker: IMarker;
  column: number;
  terminalCols: number;
}

interface TurnEntry {
  id: number;
  marker: IMarker;
  start: TurnBoundary | null;
  end: TurnBoundary | null;
  altTainted: boolean;
  captured: string | null;
  source: "enter" | "osc";
}

const MAX_TURNS = 512;
const PREVIEW_MAX_UTF16 = 180;
const CAPTURE_MAX_UTF16 = 4_000;

/** Decode the escaping shared by the native OSC 633 parser and shell hooks. */
export function decodeTerminalTurnCommand(input: string): string {
  let output = "";
  for (let index = 0; index < input.length; index += 1) {
    if (input[index] !== "\\") {
      output += input[index];
      continue;
    }
    if (input[index + 1] === "x" && /^[0-9a-fA-F]{2}$/u.test(input.slice(index + 2, index + 4))) {
      output += String.fromCharCode(Number.parseInt(input.slice(index + 2, index + 4), 16));
      index += 3;
      continue;
    }
    if (index + 1 < input.length) {
      output += input[index + 1];
      index += 1;
    } else {
      output += "\\";
    }
  }
  return output;
}

function utf16Slice(input: string, maxUnits: number): string {
  let units = 0;
  let output = "";
  for (const char of input) {
    if (units + char.length > maxUnits) break;
    output += char;
    units += char.length;
  }
  return output;
}

/** Single-line, bounded hover text; no raw newlines or outer prompt padding. */
export function cleanTerminalTurnPreview(input: string, maxUtf16 = PREVIEW_MAX_UTF16): string {
  const cleaned = cleanReadingCopy(input)
    .split("\n")
    .map((line) => line.trim())
    .filter(Boolean)
    .join(" ");
  if (cleaned.length <= maxUtf16) return cleaned;
  return `${utf16Slice(cleaned, Math.max(0, maxUtf16 - 1))}…`;
}

export function terminalTurnRailScrollLine(offsetY: number, railHeight: number, maxScroll: number): number {
  if (!Number.isFinite(maxScroll) || maxScroll <= 0 || !Number.isFinite(railHeight) || railHeight <= 0) return 0;
  return Math.round(clamp01(offsetY / railHeight) * maxScroll);
}

function firstLogicalRow(terminal: Terminal): number {
  const buffer = terminal.buffer.active;
  let row = buffer.baseY + buffer.cursorY;
  // Readline commonly echoes CRLF before the shell's pre-exec hook runs. Keep
  // that marker on the echoed command, not on the empty execution row.
  if (row > 0 && (buffer.getLine(row)?.translateToString(true).trim() ?? "") === "") row -= 1;
  while (row > 0 && buffer.getLine(row)?.isWrapped === true) row -= 1;
  return row;
}

function logicalRowPreview(terminal: Terminal, firstRow: number): string {
  const buffer = terminal.buffer.active;
  const chunks: string[] = [];
  for (let row = firstRow; row < buffer.length && chunks.length < 32; row += 1) {
    const line = buffer.getLine(row);
    if (!line) break;
    chunks.push(line.translateToString(true));
    if (buffer.getLine(row + 1)?.isWrapped !== true) break;
  }
  return cleanTerminalTurnPreview(chunks.join(""));
}

/**
 * Native OSC C is the positional turn boundary. Conversation events are not
 * zipped to buffer rows: resume/clear, injected user records, and truncation
 * make ordinal matching unsafe. Direct Enter is the weaker no-OSC fallback and
 * is promoted, never duplicated, when the matching OSC E+C arrives.
 */
export function createTerminalTurnTracker(
  terminal: Terminal,
  onChange: () => void = () => {},
): TerminalTurnTracker {
  let entries: TurnEntry[] = [];
  let nextId = 0;
  let disposed = false;
  let pendingCommand: string | null = null;
  let pendingFallback: TurnEntry | null = null;
  let pendingPromptStart: TurnBoundary | null = null;

  const addTurn = (source: TurnEntry["source"], captured: string | null): TurnEntry | null => {
    if (disposed || terminal.buffer.active.type !== "normal") return null;
    entries = entries.filter((entry) => !entry.marker.isDisposed && entry.marker.line >= 0);
    const cursorRow = terminal.buffer.active.baseY + terminal.buffer.active.cursorY;
    const marker = terminal.registerMarker(firstLogicalRow(terminal) - cursorRow);
    if (!marker) return null;
    const entry: TurnEntry = {
      id: nextId,
      marker,
      start: pendingPromptStart,
      end: null,
      altTainted: false,
      captured: captured === null ? null : utf16Slice(captured, CAPTURE_MAX_UTF16),
      source,
    };
    nextId += 1;
    entries.push(entry);
    pendingPromptStart = null;
    const removal = marker.onDispose(() => {
      removal.dispose();
      entries = entries.filter((candidate) => candidate !== entry);
      if (pendingFallback === entry) pendingFallback = null;
      onChange();
    });
    while (entries.length > MAX_TURNS) entries.shift()?.marker.dispose();
    onChange();
    return entry;
  };

  const markPromptStart = (): void => {
    if (disposed || terminal.buffer.active.type !== "normal") return;
    const entry = entries.at(-1);
    const buffer = terminal.buffer.active;
    // A is emitted before the prompt is painted. The same boundary closes the
    // previous turn and starts the next one, including same-row no-newline
    // output. C remains the rail anchor because it points at the user input.
    const marker = terminal.registerMarker(0);
    if (!marker) return;
    const boundary = { marker, column: buffer.cursorX, terminalCols: terminal.cols };
    if (entry) entry.end = boundary;
    pendingPromptStart = boundary;
    const removal = marker.onDispose(() => {
      removal.dispose();
      if (entry?.end?.marker === marker) entry.end = null;
      if (pendingPromptStart?.marker === marker) pendingPromptStart = null;
      onChange();
    });
    onChange();
  };

  const handleOsc = (protocol: 133 | 633, data: string): boolean => {
    if (disposed || terminal.buffer.active.type !== "normal") return false;
    if (data === "A") {
      pendingCommand = null;
      pendingFallback = null;
      markPromptStart();
      return false;
    }
    if (protocol === 633 && data.startsWith("E;")) {
      pendingCommand = decodeTerminalTurnCommand(data.slice(2));
      return false;
    }
    if (data !== "C") return false;
    if (pendingFallback && !pendingFallback.marker.isDisposed) {
      pendingFallback.source = "osc";
      if (pendingCommand !== null) pendingFallback.captured = utf16Slice(pendingCommand, CAPTURE_MAX_UTF16);
      pendingFallback = null;
      onChange();
    } else {
      addTurn("osc", pendingCommand);
    }
    pendingCommand = null;
    return false;
  };

  const disposables: IDisposable[] = [
    terminal.parser.registerOscHandler(133, (data) => handleOsc(133, data)),
    terminal.parser.registerOscHandler(633, (data) => handleOsc(633, data)),
    terminal.buffer.onBufferChange(() => {
      if (terminal.buffer.active.type === "alternate") {
        const entry = entries.at(-1);
        // Alt-screen contents are not part of the normal-buffer transcript.
        // Never silently join the before/after fragments into a "whole" turn.
        if (entry) entry.altTainted = true;
      }
      pendingCommand = null;
      pendingFallback = null;
      pendingPromptStart = null;
      onChange();
    }),
  ];

  const reset = (): void => {
    pendingCommand = null;
    pendingFallback = null;
    pendingPromptStart?.marker.dispose();
    pendingPromptStart = null;
    const oldEntries = entries;
    entries = [];
    for (const entry of oldEntries) {
      try {
        entry.end?.marker.dispose();
        entry.start?.marker.dispose();
        entry.marker.dispose();
      } catch {
        // The markers may already have been evicted from xterm scrollback.
      }
    }
    onChange();
  };

  return {
    markSubmitted() {
      const entry = addTurn("enter", null);
      if (entry) pendingFallback = entry;
    },
    snapshot() {
      if (disposed || terminal.buffer.active.type !== "normal") return [];
      const buffer = terminal.buffer.active;
      entries = entries.filter((entry) => !entry.marker.isDisposed && entry.marker.line >= 0);
      return entries.map((entry, index) => {
        const next = entries[index + 1];
        const promptStart = entry.start && !entry.start.marker.isDisposed && entry.start.marker.line >= 0
          ? entry.start
          : null;
        const copyLine = promptStart?.marker.line ?? entry.marker.line;
        const promptEnd = entry.end && !entry.end.marker.isDisposed && entry.end.marker.line >= copyLine
          ? entry.end
          : null;
        const stableColumns = (promptStart?.column ?? 0) === 0 || promptStart?.terminalCols === terminal.cols;
        const stableEnd = (promptEnd?.column ?? 0) === 0 || promptEnd?.terminalCols === terminal.cols;
        return {
          id: entry.id,
          line: entry.marker.line,
          copyLine,
          copyColumn: promptStart?.column ?? 0,
          endLine: promptEnd?.marker.line ?? next?.marker.line ?? buffer.baseY + buffer.cursorY,
          endColumn: promptEnd?.column ?? (next ? 0 : buffer.cursorX),
          closed: next !== undefined || promptEnd !== null,
          copyable: !entry.altTainted && (entry.start === null || promptStart !== null || entry.start.column === 0) && stableColumns && stableEnd,
          preview: entry.captured === null
            ? logicalRowPreview(terminal, entry.marker.line) || "User turn"
            : cleanTerminalTurnPreview(entry.captured),
          source: entry.source,
        };
      });
    },
    reset,
    dispose() {
      if (disposed) return;
      reset();
      disposed = true;
      for (const disposable of disposables) disposable.dispose();
    },
  };
}

/** Install the DOM scrubber as a sibling of the xterm-owned host. */
export function installTerminalTurnRail(terminal: Terminal, host: HTMLElement): TerminalTurnRailController {
  const rail = document.createElement("div");
  rail.className = "terminal-turn-rail";
  rail.dataset.actionId = "terminal.turn-rail.scrub";
  rail.tabIndex = 0;
  rail.setAttribute("role", "slider");
  rail.setAttribute("aria-label", "Conversation scroll");
  rail.setAttribute("aria-orientation", "vertical");
  host.insertAdjacentElement("afterend", rail);
  const copyLayer = document.createElement("div");
  copyLayer.className = "terminal-turn-copy-layer";
  copyLayer.setAttribute("aria-hidden", "false");
  rail.insertAdjacentElement("afterend", copyLayer);

  let disposed = false;
  let signature = "";
  let copySignature = "";
  let copyFeedback: { id: number; state: "ok" | "error" } | null = null;
  let copyTimer: number | null = null;
  let copyRequest = 0;
  let scrubPointer: number | null = null;
  const thumb = document.createElement("div");
  thumb.className = "terminal-turn-rail-thumb";
  thumb.setAttribute("aria-hidden", "true");

  function jumpTo(line: number): void {
    const buffer = terminal.buffer.active;
    const target = Math.max(0, Math.min(buffer.baseY, line));
    terminal.scrollToLine(target);
    if (host.classList.contains("xterm-host-remote")) {
      const fraction = target / Math.max(1, buffer.baseY);
      host.scrollTop = fraction * Math.max(0, host.scrollHeight - host.clientHeight);
    }
    render();
  }

  function renderCopyButtons(normal: boolean, turns: TerminalTurnSnapshot[], viewportY: number): void {
    copyLayer.classList.toggle("is-alternate", !normal);
    copyLayer.setAttribute("aria-hidden", String(!normal));
    const nextSignature = JSON.stringify({ normal, viewportY, rows: terminal.rows, turns, copyFeedback });
    if (nextSignature === copySignature) return;
    copySignature = nextSignature;
    const fragment = document.createDocumentFragment();
    if (normal) {
      const screenRect = host.querySelector(".xterm-screen")?.getBoundingClientRect();
      const layerRect = copyLayer.getBoundingClientRect();
      const rowHeight = (screenRect?.height ?? layerRect.height) / Math.max(1, terminal.rows);
      turns.forEach((turn, index) => {
        const visibleRow = turn.line - viewportY;
        if (!turn.copyable || visibleRow < 0 || visibleRow >= terminal.rows) return;
        const button = document.createElement("button");
        const feedback = copyFeedback?.id === turn.id ? copyFeedback.state : "idle";
        const label = feedback === "ok" ? "Turn copied" : feedback === "error" ? "Copy failed" : `Copy user turn ${index + 1}`;
        button.type = "button";
        button.className = "terminal-turn-copy";
        button.dataset.actionId = "terminal.turn.copy";
        button.dataset.turnIndex = String(index);
        button.dataset.turnId = String(turn.id);
        button.dataset.closed = String(turn.closed);
        button.dataset.line = String(turn.line);
        button.dataset.endLine = String(turn.endLine);
        button.dataset.endColumn = String(turn.endColumn);
        button.dataset.copyState = feedback;
        button.style.top = `${(screenRect?.top ?? layerRect.top) - layerRect.top + visibleRow * rowHeight}px`;
        button.textContent = feedback === "ok" ? "Copied" : feedback === "error" ? "Failed" : "Copy";
        button.title = `${label}: ${turn.preview}`;
        button.setAttribute("aria-label", `${label}: ${turn.preview}`);
        button.addEventListener("pointerdown", (event) => {
          event.preventDefault();
          event.stopPropagation();
        });
        button.addEventListener("pointerup", (event) => event.stopPropagation());
        button.addEventListener("click", (event) => {
          event.preventDefault();
          event.stopPropagation();
          const current = tracker.snapshot().find((candidate) => candidate.id === turn.id);
          if (!current) return;
          const text = terminalTurnCopyText(terminal, current);
          const request = ++copyRequest;
          copyFeedback = null;
          if (copyTimer !== null) window.clearTimeout(copyTimer);
          void copyTextToClipboard(text).then((ok) => {
            if (disposed || request !== copyRequest) return;
            copyFeedback = { id: turn.id, state: ok ? "ok" : "error" };
            copySignature = "";
            render();
            copyTimer = window.setTimeout(() => {
              if (disposed || request !== copyRequest) return;
              copyFeedback = null;
              copyTimer = null;
              copySignature = "";
              render();
            }, 1500);
          });
        });
        fragment.appendChild(button);
      });
    }
    copyLayer.replaceChildren(fragment);
  }

  function render(): void {
    if (disposed) return;
    const buffer = terminal.buffer.active;
    const normal = buffer.type === "normal";
    const turns = tracker.snapshot();
    renderCopyButtons(normal, turns, buffer.viewportY);
    const maxScroll = Math.max(0, buffer.baseY);
    rail.setAttribute("aria-hidden", String(!normal));
    rail.classList.toggle("is-alternate", !normal);
    rail.setAttribute("aria-valuemin", "0");
    rail.setAttribute("aria-valuemax", String(maxScroll));
    rail.setAttribute("aria-valuenow", String(Math.max(0, Math.min(maxScroll, buffer.viewportY))));
    rail.setAttribute("aria-valuetext", maxScroll > 0 ? `Line ${buffer.viewportY + 1} of ${maxScroll + 1}` : "No scrollback");
    rail.dataset.turnCount = String(normal ? turns.length : 0);
    const thumbHeight = Math.min(100, maxScroll > 0 ? Math.max(8, (terminal.rows / Math.max(1, buffer.length)) * 100) : 100);
    const thumbTop = maxScroll > 0 ? clamp01(buffer.viewportY / maxScroll) * (100 - thumbHeight) : 0;
    thumb.style.height = `${thumbHeight}%`;
    thumb.style.top = `${thumbTop}%`;

    // Scroll events update only the thumb/ARIA position. Rebuild turn buttons
    // only when buffer geometry, markers, or their previews actually change.
    const nextSignature = JSON.stringify({ normal, baseY: buffer.baseY, rows: terminal.rows, turns });
    if (nextSignature === signature) return;
    signature = nextSignature;
    const fragment = document.createDocumentFragment();
    fragment.appendChild(thumb);

    turns.forEach((turn, index) => {
      const dot = document.createElement("button");
      dot.type = "button";
      dot.className = "terminal-turn-rail-dot";
      dot.dataset.actionId = "terminal.turn-rail.jump";
      dot.dataset.turnIndex = String(index);
      dot.dataset.line = String(turn.line);
      dot.dataset.source = turn.source;
      dot.style.top = `${clamp01(turn.line / (maxScroll > 0 ? maxScroll : Math.max(1, terminal.rows - 1))) * 100}%`;
      dot.title = turn.preview;
      dot.setAttribute("aria-label", `Jump to user turn ${index + 1}: ${turn.preview}`);
      const tooltip = document.createElement("span");
      tooltip.className = "terminal-turn-rail-preview";
      tooltip.dataset.actionId = "terminal.turn-rail.preview";
      tooltip.setAttribute("role", "tooltip");
      tooltip.textContent = turn.preview;
      dot.appendChild(tooltip);
      dot.addEventListener("pointerdown", (event) => event.stopPropagation());
      dot.addEventListener("pointerup", (event) => event.stopPropagation());
      dot.addEventListener("click", (event) => {
        event.preventDefault();
        event.stopPropagation();
        const current = tracker.snapshot().find((candidate) => candidate.id === turn.id);
        if (current) jumpTo(current.line);
      });
      fragment.appendChild(dot);
    });
    rail.replaceChildren(fragment);
  }

  const tracker = createTerminalTurnTracker(terminal, render);

  const scrubTo = (event: PointerEvent): void => {
    const rect = rail.getBoundingClientRect();
    jumpTo(terminalTurnRailScrollLine(event.clientY - rect.top, rail.clientHeight || rect.height, terminal.buffer.active.baseY));
  };
  rail.addEventListener("pointerdown", (event) => {
    if (terminal.buffer.active.type !== "normal") return;
    event.preventDefault();
    event.stopPropagation();
    scrubPointer = event.pointerId;
    if (Number.isFinite(event.pointerId)) {
      try {
        rail.setPointerCapture(event.pointerId);
      } catch {
        // Synthetic events and older WebViews may not expose an active pointer.
      }
    }
    scrubTo(event);
  });
  rail.addEventListener("pointermove", (event) => {
    if (scrubPointer !== event.pointerId) return;
    event.preventDefault();
    event.stopPropagation();
    scrubTo(event);
  });
  for (const type of ["pointerup", "pointercancel"] as const) {
    rail.addEventListener(type, (event) => {
      if (scrubPointer !== event.pointerId) return;
      event.stopPropagation();
      scrubPointer = null;
    });
  }
  rail.addEventListener("keydown", (event) => {
    if (terminal.buffer.active.type !== "normal") return;
    if (event.key === "Home") terminal.scrollToLine(0);
    else if (event.key === "End") terminal.scrollToBottom();
    else if (event.key === "PageUp") terminal.scrollLines(-terminal.rows);
    else if (event.key === "PageDown") terminal.scrollLines(terminal.rows);
    else if (event.key === "ArrowUp") terminal.scrollLines(-1);
    else if (event.key === "ArrowDown") terminal.scrollLines(1);
    else return;
    event.preventDefault();
    event.stopPropagation();
    render();
  });

  const onHostScroll = (): void => render();
  // Remote/mobile scrolling moves the outer host, not xterm's own viewport.
  host.addEventListener("scroll", onHostScroll, { passive: true });
  const disposables: IDisposable[] = [
    terminal.onWriteParsed(render),
    terminal.onScroll(render),
    terminal.onResize(render),
    { dispose: () => host.removeEventListener("scroll", onHostScroll) },
  ];
  render();

  return {
    markSubmitted() {
      tracker.markSubmitted();
    },
    reset() {
      copyRequest += 1;
      copyFeedback = null;
      if (copyTimer !== null) window.clearTimeout(copyTimer);
      copyTimer = null;
      tracker.reset();
      signature = "";
      copySignature = "";
      render();
    },
    dispose() {
      if (disposed) return;
      copyRequest += 1;
      if (copyTimer !== null) window.clearTimeout(copyTimer);
      tracker.dispose();
      disposed = true;
      for (const disposable of disposables) disposable.dispose();
      rail.remove();
      copyLayer.remove();
    },
  };
}
