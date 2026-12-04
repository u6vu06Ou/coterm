import { describe, expect, it } from "vitest";
import xtermHeadless, { type Terminal as XtermTerminal } from "@xterm/headless";
import type { Terminal } from "@xterm/xterm";
import { replaceTerminalBuffer } from "../../src/renderer/src/components/terminal-replay";
import {
  SHELL_INPUT_MODES_RESET,
  withTerminalInputSafetyReset,
} from "../../src/renderer/src/components/terminal-input-safety";

const { Terminal: HeadlessTerminal } = xtermHeadless;

interface MouseEventFixture {
  col: number;
  row: number;
  x: number;
  y: number;
  button: number;
  action: number;
  ctrl: boolean;
  alt: boolean;
  shift: boolean;
}

interface HeadlessCoreFixture {
  coreMouseService: {
    triggerMouseEvent(event: MouseEventFixture): boolean;
  };
  coreService: {
    decPrivateModes: { sendFocus: boolean };
    triggerDataEvent(data: string, wasUserInput?: boolean): void;
  };
}

function core(term: XtermTerminal): HeadlessCoreFixture {
  return (term as unknown as { _core: HeadlessCoreFixture })._core;
}

function writeAndFlush(term: XtermTerminal, data: string): Promise<void> {
  return new Promise((resolve) => term.write(data, resolve));
}

/** Drive the headless CoreMouseService encoding path. NONE + MOVE is 3 + 32,
 * hence the standard SGR code 35. Browser xterm 6.1 uses the equivalent
 * MouseStateService implementation; Coterm supports both private API shapes. */
function emitMouseMove(term: XtermTerminal): boolean {
  return core(term).coreMouseService.triggerMouseEvent({
    col: 7, row: 1, x: 80, y: 20,
    button: 3, action: 32,
    ctrl: false, alt: false, shift: false,
  });
}

describe("terminal shell-input safety", () => {
  it("TUI mouse enabled -> unclean exit -> shell prompt -> no mouse bytes to PTY", async () => {
    const term = new HeadlessTerminal({ allowProposedApi: true, cols: 80, rows: 24 });
    const ptyWrites: string[] = [];
    term.onData((data) => ptyWrites.push(data));
    await writeAndFlush(term, "\x1b[?1003h\x1b[?1006h\x1b[?1004h\x1b[?2004h");
    expect(term.modes.mouseTrackingMode).toBe("any");
    expect(term.modes.bracketedPasteMode).toBe(true);
    expect(core(term).coreService.decPrivateModes.sendFocus).toBe(true);

    expect(emitMouseMove(term)).toBe(true);
    // The original encoder is standard, complete SGR. The screenshot's missing
    // ESC / prefix is downstream shell echo, not coordinate serialization here.
    expect(ptyWrites.at(-1)).toBe("\x1b[<35;8;2M");

    // The TUI process exits without ?1003l/?1006l. Rust appends the same reset
    // to the prompt output burst before this renderer receives it.
    const writesBeforePrompt = ptyWrites.length;
    await writeAndFlush(term, withTerminalInputSafetyReset("\x1b]133;A\x07PS D:\\repo> "));
    expect(term.modes.mouseTrackingMode).toBe("none");
    expect(term.modes.bracketedPasteMode).toBe(false);
    expect(core(term).coreService.decPrivateModes.sendFocus).toBe(false);
    expect(emitMouseMove(term)).toBe(false);
    expect(ptyWrites).toHaveLength(writesBeforePrompt);
    term.dispose();
  });

  it("ends four replacement replay cycles in shell-safe input modes", async () => {
    const term = new HeadlessTerminal({ allowProposedApi: true, cols: 80, rows: 24 });
    for (let cycle = 0; cycle < 4; cycle++) {
      await replaceTerminalBuffer(
        term as unknown as Terminal,
        "\x1b[?1003h\x1b[?1006h\x1b[?1004h\x1b[?2004hREPLAYED_TUI",
        () => undefined,
      );
      expect(term.modes.mouseTrackingMode).toBe("none");
      expect(term.modes.bracketedPasteMode).toBe(false);
      expect(core(term).coreService.decPrivateModes.sendFocus).toBe(false);
      expect(term.buffer.active.getLine(0)?.translateToString(true)).toContain("REPLAYED_TUI");
    }
    term.dispose();
  });

  it("resets every required mouse, focus and bracketed-paste protocol", () => {
    for (const mode of [1000, 1002, 1003, 1004, 1005, 1006, 1015, 2004]) {
      expect(SHELL_INPUT_MODES_RESET).toContain(`\x1b[?${mode}l`);
    }
  });
});
