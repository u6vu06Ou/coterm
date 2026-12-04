import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { customProfilesSchema } from "../../src/shared/schema";
import { isPlaceholderSessionTitle } from "../../src/shared/terminal";
import type { TerminalTranscriptMessage } from "../../src/shared/types";
import {
  keepFinalTurnOutputs,
  readerMessageLabel,
} from "../../src/renderer/src/components/terminal-reader/terminal-reader-state";

describe("AGY session-title placeholders", () => {
  it("rejects launcher names and keeps real summaries", () => {
    for (const title of ["agy", "AGY", "agy.exe", "agy.cmd", "antigravity", "◐ agy.exe", "✳ Antigravity"]) {
      expect(isPlaceholderSessionTitle(title), title).toBe(true);
    }
    expect(isPlaceholderSessionTitle("agy-team")).toBe(false);
    expect(isPlaceholderSessionTitle("修 AGY 閱讀模式")).toBe(false);
  });
});

describe("AGY transcript reader compatibility", () => {
  const message = (id: string, text: string, endsTurn?: boolean): TerminalTranscriptMessage => ({
    id,
    role: "assistant",
    kind: "message",
    text,
    timestamp: null,
    provider: "agy",
    model: "gemini-3-pro",
    ...(endsTurn === undefined ? {} : { endsTurn }),
  });

  it("uses the generic agent label and preserves every completed AGY reply", () => {
    const input = [
      message("agy-1", "第一段", true),
      message("agy-2", "工具過渡"),
      message("agy-3", "最終回答", true),
    ];
    expect(readerMessageLabel(input[0]!)).toBe("Agent");
    expect(keepFinalTurnOutputs(input).map((entry) => entry.id)).toEqual(["agy-1", "agy-3"]);
  });
});

describe("AGY profile UI and schema wiring", () => {
  it("gives agy and agy-* the official rainbow treatment", () => {
    const source = readFileSync("src/renderer/src/components/TerminalDock.tsx", "utf8");
    const declaration = /const officialRainbow =([\s\S]*?);\r?\n/.exec(source)?.[1] ?? "";
    expect(declaration).toContain('info.agentProfile === "agy"');
    expect(declaration).toContain('Boolean(info.agentProfile?.startsWith("agy-"))');
  });

  it("reserves agy without banning independent agy-* custom profiles", () => {
    const reserved = customProfilesSchema.safeParse({ agy: { local: false, env: {} } });
    expect(reserved.success).toBe(false);
    if (!reserved.success) {
      expect(reserved.error.issues.some((issue) => issue.message.includes("agy"))).toBe(true);
    }
    expect(customProfilesSchema.safeParse({ "agy-custom": { local: false, env: {} } }).success).toBe(true);
  });
});
