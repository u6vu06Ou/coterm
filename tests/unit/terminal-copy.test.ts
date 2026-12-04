import { describe, expect, it } from "vitest";
import type { Terminal } from "@xterm/xterm";
import { cleanTerminalCopy } from "../../src/shared/value";
import { cellAccurateSelectionText, installTerminalCopy } from "../../src/renderer/src/components/terminal-copy";

interface FakeCell { chars: string; width: number }

function fakeTerminal(rows: Array<{ text: string; wrapped?: boolean }>, selection = "abcdefgh   "): Terminal {
  return {
    cols: 6,
    hasSelection: () => true,
    getSelection: () => selection,
    getSelectionPosition: () => ({ start: { x: 0, y: 0 }, end: { x: 2, y: 1 } }),
    buffer: { active: {
      getNullCell: () => ({}),
      getLine: (y: number) => {
        const row = rows[y];
        if (!row) return undefined;
        const cells: FakeCell[] = [...row.text].map((chars) => ({ chars, width: 1 }));
        return {
          length: cells.length,
          isWrapped: row.wrapped ?? false,
          getCell: (x: number) => {
            const cell = cells[x];
            return cell ? { getChars: () => cell.chars, getWidth: () => cell.width } : null;
          },
        };
      },
    } },
  } as unknown as Terminal;
}

describe("U1 terminal clipboard acceptance", () => {
  it("rejoins an xterm soft wrap without row padding or a hard newline", () => {
    const terminal = fakeTerminal([{ text: "abcdef" }, { text: "gh   ", wrapped: true }]);
    expect(cellAccurateSelectionText(terminal)).toBe("abcdefgh");
  });

  it("normalizes CRLF and removes only outer newlines, trailing padding, and hanging indent", () => {
    expect(cleanTerminalCopy("\r\nfirst line   \r\n  continuation  \r\n\r\n")).toBe("first line\ncontinuation");
    expect(cleanTerminalCopy("  if (ready) {\r\n    work();\r\n  }")).toBe("  if (ready) {\n    work();\n  }");
  });

  it("uses the same clean text for a native/context-menu clipboard event", () => {
    const terminal = fakeTerminal([{ text: "abcdef" }, { text: "gh   ", wrapped: true }]);
    let listener: ((event: ClipboardEvent) => void) | undefined;
    const host = {
      addEventListener: (_name: string, callback: (event: ClipboardEvent) => void) => { listener = callback; },
      removeEventListener: () => undefined,
    } as unknown as HTMLElement;
    const dispose = installTerminalCopy(terminal, host);
    let copied = "";
    let prevented = false;
    let stopped = false;
    const event = {
      clipboardData: { setData: (_type: string, text: string) => { copied = text; } },
      preventDefault: () => { prevented = true; },
      stopImmediatePropagation: () => { stopped = true; },
    } as unknown as ClipboardEvent;
    listener!(event);
    expect(copied).toBe("abcdefgh");
    expect(prevented).toBe(true);
    expect(stopped).toBe(true);
    dispose();
  });
});
