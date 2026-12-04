import { describe, expect, it } from "vitest";
import type { TerminalTranscriptMessage } from "@shared/types";
import { cleanReadingCopy } from "../../src/shared/value";
import { replaceReadingSelectionText } from "../../src/renderer/src/components/terminal-reader/reading-copy";
import { buildCopyAllText } from "../../src/renderer/src/components/terminal-reader/terminal-reader-state";

const message = (text: string): TerminalTranscriptMessage => ({
  id: "a1",
  role: "assistant",
  kind: "message",
  timestamp: null,
  text,
});

describe("U1 reading-view clipboard acceptance", () => {
  it("normalizes CRLF, removes row padding and outer newlines, but preserves code indentation", () => {
    expect(cleanReadingCopy("\r\nfirst paragraph   \r\n  indented code  \r\nlast \t\n\n")).toBe(
      "first paragraph\n  indented code\nlast",
    );
  });

  it("leaves genuine paragraph breaks alone; CSS soft wraps never arrive as copied newlines", () => {
    expect(cleanReadingCopy("one visually wrapped line\n\nnext paragraph")).toBe(
      "one visually wrapped line\n\nnext paragraph",
    );
  });

  it("replaces a native reading selection with the clean text and stops the default writer", () => {
    let copied = "";
    let prevented = false;
    let stopped = false;
    const event = {
      clipboardData: { setData: (_type: string, text: string) => { copied = text; } },
      preventDefault: () => { prevented = true; },
      stopPropagation: () => { stopped = true; },
    };
    expect(replaceReadingSelectionText(event, "\nanswer   \r\n  keep indent\n")).toBe(true);
    expect(copied).toBe("answer\n  keep indent");
    expect(prevented).toBe(true);
    expect(stopped).toBe(true);
  });

  it("cleans every reader message before assembling copy-all blocks", () => {
    expect(buildCopyAllText([message("\nanswer   \r\n\r\n"), message("\nnext  \n")])).toBe(
      "Agent:\nanswer\n\nAgent:\nnext",
    );
  });
});
