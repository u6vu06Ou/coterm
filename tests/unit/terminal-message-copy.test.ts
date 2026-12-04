import { afterEach, describe, expect, it } from "vitest";
import xtermHeadless, { type Terminal as HeadlessTerminal } from "@xterm/headless";
import type { Terminal } from "@xterm/xterm";
import { terminalTurnCopyText } from "../../src/renderer/src/components/terminal-message-copy";
import { createTerminalTurnTracker } from "../../src/renderer/src/components/terminal-turn-rail";
import { replaceTerminalBuffer } from "../../src/renderer/src/components/terminal-replay";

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

const cleanups: Array<() => void> = [];
afterEach(() => {
  while (cleanups.length > 0) cleanups.pop()!();
});

describe("U4 PTY turn-block clipboard acceptance", () => {
  it("copies each complete turn, excluding the following command and fresh prompt", async () => {
    const term = new Headless({ allowProposedApi: true, cols: 20, rows: 12, scrollback: 100 });
    const terminal = asXterm(term);
    const tracker = createTerminalTurnTracker(terminal);
    cleanups.push(() => { tracker.dispose(); term.dispose(); });
    const softWrapped = `第一回合🙂${"x".repeat(30)}`;

    await writeAndFlush(term, `$ echo first${osc("133;C")}\r\n${softWrapped}   \r\n`);
    await writeAndFlush(term, `${osc("633;A")}$ echo second${osc("133;C")}\r\nsecond output   \r\n${osc("633;A")}$ `);
    const turns = tracker.snapshot();

    expect(turns).toHaveLength(2);
    expect(terminalTurnCopyText(terminal, turns[0]!)).toBe(`$ echo first\n${softWrapped}`);
    expect(terminalTurnCopyText(terminal, turns[1]!)).toBe("$ echo second\nsecond output");

    term.resize(26, 12);
    const resizedTurns = tracker.snapshot();
    expect(terminalTurnCopyText(terminal, resizedTurns[0]!)).toBe(`$ echo first\n${softWrapped}`);
    expect(terminalTurnCopyText(terminal, resizedTurns[1]!)).toBe("$ echo second\nsecond output");
  });

  it("separates adjacent turns when output has no trailing newline", async () => {
    const term = new Headless({ allowProposedApi: true, cols: 40, rows: 5, scrollback: 20 });
    const terminal = asXterm(term);
    const tracker = createTerminalTurnTracker(terminal);
    cleanups.push(() => { tracker.dispose(); term.dispose(); });

    await writeAndFlush(term, `$ printf x${osc("133;C")}PRINTED${osc("633;A")}$ printf y${osc("133;C")}SECOND${osc("633;A")}$ `);
    const turns = tracker.snapshot();

    expect(turns).toHaveLength(2);
    expect(turns[0]!.closed).toBe(true);
    expect(terminalTurnCopyText(terminal, turns[0]!)).toBe("$ printf xPRINTED");
    expect(terminalTurnCopyText(terminal, turns[1]!)).toBe("$ printf ySECOND");

    term.resize(20, 5);
    const resizedTurns = tracker.snapshot();
    expect(resizedTurns.map((turn) => turn.copyable)).toEqual([false, false]);
    expect(terminalTurnCopyText(terminal, resizedTurns[0]!)).toBe("");
    expect(terminalTurnCopyText(terminal, resizedTurns[1]!)).toBe("");
  });

  it("does not copy empty, stale, or alternate-buffer turn ranges", async () => {
    const term = new Headless({ allowProposedApi: true, cols: 20, rows: 5, scrollback: 20 });
    const terminal = asXterm(term);
    const tracker = createTerminalTurnTracker(terminal);
    cleanups.push(() => { tracker.dispose(); term.dispose(); });

    await writeAndFlush(term, `$ normal${osc("133;C")}\r\noutput\r\n${osc("633;A")}$ `);
    const [turn] = tracker.snapshot();
    await writeAndFlush(term, "\x1b[?1049h");

    expect(terminalTurnCopyText(terminal, turn!)).toBe("");
    expect(terminalTurnCopyText(terminal, { ...turn!, copyLine: 999, endLine: 1000 })).toBe("");

    await writeAndFlush(term, "\x1b[?1049l");
    const [taintedTurn] = tracker.snapshot();
    expect(taintedTurn!.copyable).toBe(false);
    expect(terminalTurnCopyText(terminal, taintedTurn!)).toBe("");
  });

  it("copies a live normal-buffer turn only through the click-time cursor", async () => {
    const term = new Headless({ allowProposedApi: true, cols: 30, rows: 5, scrollback: 20 });
    const terminal = asXterm(term);
    const tracker = createTerminalTurnTracker(terminal);
    cleanups.push(() => { tracker.dispose(); term.dispose(); });

    await writeAndFlush(term, `$ live${osc("133;C")}\r\nPARTIAL`);
    const [turn] = tracker.snapshot();
    expect(turn!.closed).toBe(false);
    expect(terminalTurnCopyText(terminal, turn!)).toBe("$ live\nPARTIAL");
  });

  it("drains stale queued writes before synchronous replay, preserving copy text", async () => {
    const term = new Headless({ allowProposedApi: true, cols: 30, rows: 8, scrollback: 100 });
    const terminal = asXterm(term);
    const tracker = createTerminalTurnTracker(terminal);
    cleanups.push(() => { tracker.dispose(); term.dispose(); });
    const replay = `$ echo first${osc("133;C")}\r\nfirst output\r\n${osc("633;A")}$ echo second${osc("133;C")}\r\nOUTPUT_79\r\nOUTPUT_80\r\n${osc("633;A")}$ `;
    const replayCopy = async (): Promise<string> => {
      term.write(`\x1bc$ stale${osc("133;C")}\r\nMUST_NOT_CROSS_RESET`);
      await replaceTerminalBuffer(terminal, replay, () => tracker.reset());
      const turns = tracker.snapshot();
      expect(turns).toHaveLength(2);
      return terminalTurnCopyText(terminal, turns[1]!);
    };

    expect(await replayCopy()).toBe("$ echo second\nOUTPUT_79\nOUTPUT_80");
    term.resize(18, 8);
    expect(await replayCopy()).toBe("$ echo second\nOUTPUT_79\nOUTPUT_80");
  });
});
