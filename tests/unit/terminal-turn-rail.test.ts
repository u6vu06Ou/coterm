import { afterEach, describe, expect, it } from "vitest";
import xtermHeadless, { type Terminal as HeadlessTerminal } from "@xterm/headless";
import type { Terminal } from "@xterm/xterm";
import {
  cleanTerminalTurnPreview,
  createTerminalTurnTracker,
  decodeTerminalTurnCommand,
  terminalTurnRailScrollLine,
} from "../../src/renderer/src/components/terminal-turn-rail";

const { Terminal: Headless } = xtermHeadless;

function writeAndFlush(term: HeadlessTerminal, data: string): Promise<void> {
  return new Promise((resolve) => term.write(data, resolve));
}

function osc(body: string): string {
  return `\x1b]${body}\x07`;
}

function asXterm(term: HeadlessTerminal): Terminal {
  return term as unknown as Terminal;
}

function fixture(cols = 24, rows = 5, scrollback = 100) {
  const term = new Headless({ allowProposedApi: true, cols, rows, scrollback });
  const tracker = createTerminalTurnTracker(asXterm(term));
  return { term, tracker };
}

const cleanups: Array<() => void> = [];
afterEach(() => {
  while (cleanups.length > 0) cleanups.pop()!();
});

describe("terminal turn rail", () => {
  it("decodes OSC command escapes and bounds preview text without broken Unicode", () => {
    expect(decodeTerminalTurnCommand(String.raw`printf\x20hello\x3b\\done`)).toBe("printf hello;\\done");
    expect(cleanTerminalTurnPreview(" \r\n  第一段  \n第二段\t \n")).toBe("第一段 第二段");
    const preview = cleanTerminalTurnPreview("🙂".repeat(200), 20);
    expect(preview.length).toBeLessThanOrEqual(20);
    expect(preview).not.toMatch(/[\uD800-\uDBFF]$/u);
    expect(preview.endsWith("…")).toBe(true);
  });

  it("creates one turn per OSC pre-exec across split chunks and locates its buffer line", async () => {
    const { term, tracker } = fixture();
    cleanups.push(() => { tracker.dispose(); term.dispose(); });
    await writeAndFlush(term, `${osc("633;A")}$ alpha beta${osc("633;B")}`);
    await writeAndFlush(term, `\x1b]633;E;alpha\\x20be`);
    await writeAndFlush(term, `ta\x07${osc("133;C")}\r\n`);
    await writeAndFlush(term, `${osc("633;A")}$ second${osc("633;B")}${osc("633;E;second")}${osc("633;C")}\r\n`);
    for (let index = 0; index < 18; index += 1) await writeAndFlush(term, `filler ${index}\r\n`);

    const turns = tracker.snapshot();
    expect(turns).toHaveLength(2);
    expect(turns.map((turn) => turn.id)).toEqual([0, 1]);
    expect(turns[0]!.preview).toBe("alpha beta");
    term.scrollToBottom();
    term.scrollToLine(turns[0]!.line);
    expect(term.buffer.active.viewportY).toBe(turns[0]!.line);
  });

  it("anchors OSC emitted after Readline's newline to the preceding echoed row", async () => {
    const { term, tracker } = fixture();
    cleanups.push(() => { tracker.dispose(); term.dispose(); });
    await writeAndFlush(term, "$ printf after-newline\r\n");
    await writeAndFlush(term, `${osc("633;E;printf\\x20after-newline")}${osc("133;C")}${"s".repeat(140)}\r\n`);
    expect(tracker.snapshot()).toHaveLength(1);
    expect(tracker.snapshot()[0]!.line).toBe(0);
    expect(tracker.snapshot()[0]!.preview).toBe("printf after-newline");
  });

  it("places soft-wrapped turns at their first physical row and refreshes lazy preview text", async () => {
    const { term, tracker } = fixture(12, 4, 50);
    cleanups.push(() => { tracker.dispose(); term.dispose(); });
    await writeAndFlush(term, `$ ${"華".repeat(20)}${osc("133;C")}\r\n`);
    await writeAndFlush(term, `${"x".repeat(48)}\r\n`);
    const turns = tracker.snapshot();
    expect(turns).toHaveLength(1);
    expect(term.buffer.active.getLine(turns[0]!.line + 1)?.isWrapped).toBe(true);
    expect(turns[0]!.line).toBe(0);
    expect(turns[0]!.preview).toContain("華華");
  });

  it("deduplicates the weaker Enter fallback when authoritative OSC arrives", async () => {
    const { term, tracker } = fixture();
    cleanups.push(() => { tracker.dispose(); term.dispose(); });
    await writeAndFlush(term, "$ echo fallback");
    tracker.markSubmitted();
    await writeAndFlush(term, `\r\n${osc("633;E;echo\\x20fallback")}${osc("133;C")}`);
    await writeAndFlush(term, `${"y".repeat(140)}\r\n`);
    const turns = tracker.snapshot();
    expect(turns).toHaveLength(1);
    expect(turns[0]!.source).toBe("osc");
    expect(turns[0]!.preview).toBe("echo fallback");
  });

  it("suppresses alternate-screen turns and restores normal-buffer navigation", async () => {
    const { term, tracker } = fixture();
    cleanups.push(() => { tracker.dispose(); term.dispose(); });
    await writeAndFlush(term, `$ normal${osc("133;C")}\r\n${"z".repeat(150)}\r\n`);
    expect(tracker.snapshot()).toHaveLength(1);
    await writeAndFlush(term, `\x1b[?1049h$ tui${osc("133;C")}`);
    expect(tracker.snapshot()).toHaveLength(0);
    await writeAndFlush(term, "\x1b[?1049l");
    expect(tracker.snapshot()).toHaveLength(1);
  });

  it("clears stale turns before authoritative replay and reconstructs them from OSC", async () => {
    const { term, tracker } = fixture();
    cleanups.push(() => { tracker.dispose(); term.dispose(); });
    await writeAndFlush(term, `$ old${osc("133;C")}\r\n${"q".repeat(140)}\r\n`);
    expect(tracker.snapshot()).toHaveLength(1);
    tracker.reset();
    term.reset();
    expect(tracker.snapshot()).toHaveLength(0);
    await writeAndFlush(term, `$ replayed${osc("633;E;replayed")}${osc("133;C")}\r\n${"r".repeat(140)}\r\n`);
    expect(tracker.snapshot().map((turn) => turn.preview)).toEqual(["replayed"]);
  });

  it("drops evicted markers and maps rail dragging onto the scroll range", async () => {
    const { term, tracker } = fixture(24, 5, 8);
    cleanups.push(() => { tracker.dispose(); term.dispose(); });
    await writeAndFlush(term, `$ old${osc("133;C")}\r\n`);
    for (let index = 0; index < 80; index += 1) await writeAndFlush(term, `line ${index}\r\n`);
    await writeAndFlush(term, `$ latest${osc("133;C")}\r\n${"n".repeat(100)}\r\n`);
    expect(tracker.snapshot()).toHaveLength(1);
    expect(terminalTurnRailScrollLine(50, 100, 400)).toBe(200);
    expect(terminalTurnRailScrollLine(-5, 100, 400)).toBe(0);
    expect(terminalTurnRailScrollLine(105, 100, 400)).toBe(400);
  });
});
