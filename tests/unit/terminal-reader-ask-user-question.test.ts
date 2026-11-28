import { readFileSync } from "node:fs";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import type { TerminalTranscriptMessage } from "@shared/types";
import { parseClaudeTranscriptRecord, reconcileClaudeAskUserQuestions } from "../../src/main/terminal/claude-transcript-parser";
import { ConversationReader } from "../../src/renderer/src/components/terminal-reader/ConversationReader";
import { keepFinalTurnOutputs, readerPendingEchoSettled } from "../../src/renderer/src/components/terminal-reader/terminal-reader-state";

const fixtureRecords = readFileSync(new URL("../fixtures/claude-ask-user-question.jsonl", import.meta.url), "utf8")
  .trim()
  .split("\n")
  .map((line) => JSON.parse(line) as unknown);

function parsedFixture(): TerminalTranscriptMessage[] {
  return reconcileClaudeAskUserQuestions(fixtureRecords.map((record, index) => parseClaudeTranscriptRecord(record, index)));
}

describe("Claude AskUserQuestion transcript reader", () => {
  it("parses every question, header, and option as an unanswered card", () => {
    const message = parseClaudeTranscriptRecord(fixtureRecords[0], 0);
    expect(message).toMatchObject({
      id: "claude-0",
      role: "assistant",
      kind: "ask_user_question",
      askUserQuestion: {
        toolUseId: "toolu_ask_123",
        answers: null,
      },
    });
    expect(message?.askUserQuestion?.questions).toHaveLength(3);
    expect(message?.askUserQuestion?.questions[0]).toEqual({
      question: "Which implementation approach should I use?",
      header: "Approach",
      multiSelect: false,
      options: [
        { label: "Parser", description: "Parse the native transcript records." },
        { label: "Terminal output", description: "Scrape the visible terminal screen." },
      ],
    });
  });

  it("matches the tool_result by tool_use_id and prefers structured answers, including Other", () => {
    const messages = parsedFixture();
    const cards = messages.filter((message) => message.kind === "ask_user_question");
    expect(cards).toHaveLength(1);
    expect(cards[0]?.askUserQuestion?.answers).toEqual({
      "Which implementation approach should I use?": "Parser",
      "Which scope should the change cover?": "Other: reader plus its parser",
      "May I continue?": "Yes",
    });
    expect(cards[0]?.timestamp).toBe("2026-11-28T10:00:08.000Z");
    expect(keepFinalTurnOutputs(messages).map((message) => message.kind)).toEqual([
      "ask_user_question",
      "message",
      "message",
    ]);
  });

  it("falls back to parsing tool_result text when toolUseResult is absent", () => {
    const withoutStructuredResult = fixtureRecords.map((record) => {
      if (!record || typeof record !== "object" || !("toolUseResult" in record)) return record;
      const { toolUseResult: _toolUseResult, ...textOnly } = record;
      return textOnly;
    });
    const [card] = reconcileClaudeAskUserQuestions(
      withoutStructuredResult.slice(0, 2).map((record, index) => parseClaudeTranscriptRecord(record, index)),
    ).filter((message) => message.kind === "ask_user_question");
    expect(card?.askUserQuestion?.answers?.["Which scope should the change cover?"]).toBe("Other: reader plus its parser");
    expect(card?.askUserQuestion?.questions).toHaveLength(3);
    expect(card?.askUserQuestion?.questions[0]?.header).toBe("Approach");
    expect(card?.askUserQuestion?.questions[0]?.options).toHaveLength(2);
  });

  it("renders a waiting card and then the selected answers", () => {
    const waiting = parseClaudeTranscriptRecord(fixtureRecords[0], 0)!;
    const waitingHtml = renderToStaticMarkup(createElement(ConversationReader, { messages: [waiting], emptyLabel: "empty" }));
    expect(waitingHtml).toContain("等待你的回答");
    expect(waitingHtml).toContain("Which implementation approach should I use?");
    expect(waitingHtml).toContain("Approach");
    expect(waitingHtml).toContain("Parser");
    expect(waitingHtml).toContain("Parse the native transcript records.");
    expect(waitingHtml).toContain("May I continue?");

    const answered = parsedFixture().find((message) => message.kind === "ask_user_question")!;
    const answeredHtml = renderToStaticMarkup(createElement(ConversationReader, { messages: [answered], emptyLabel: "empty" }));
    expect(answeredHtml).toContain("已回答");
    expect(answeredHtml).toContain("Other: reader plus its parser");
    expect(answeredHtml).not.toContain("等待你的回答");
  });

  it("clears the entered echo for an AskUserQuestion result or a later assistant reply", () => {
    const enteredAt = Date.parse("2026-11-28T10:00:05.000Z");
    const pending = { text: "Other: reader plus its parser", entered: true, enteredAt };
    const unanswered = [parseClaudeTranscriptRecord(fixtureRecords[0], 0)!];
    expect(readerPendingEchoSettled(pending, unanswered)).toBe(false);
    expect(readerPendingEchoSettled(pending, parsedFixture())).toBe(true);

    const laterAssistantOnly = [
      ...unanswered,
      parseClaudeTranscriptRecord(fixtureRecords[2], 2)!,
    ];
    expect(readerPendingEchoSettled(pending, laterAssistantOnly)).toBe(true);
    expect(readerPendingEchoSettled(
      { ...pending, text: "A different answer", enteredAt: Date.parse("2026-11-28T10:00:20.000Z") },
      parsedFixture(),
    )).toBe(false);
  });

  it("uses the transcript baseline instead of comparing phone and PC clocks", () => {
    const question = parseClaudeTranscriptRecord(fixtureRecords[0], 0)!;
    const reply = parseClaudeTranscriptRecord(fixtureRecords[2], 2)!;
    const messages = [question, reply];
    const pending = {
      text: "A new instruction",
      entered: true,
      // The phone is ten minutes ahead of every transcript timestamp.
      enteredAt: Date.parse("2026-11-28T10:10:05.000Z"),
    };
    // The reply was already visible at Enter: it must not clear the new echo.
    expect(readerPendingEchoSettled(pending, messages, messages.length)).toBe(false);
    // The same reply arrived after the baseline: its position, not its PC
    // timestamp, proves that the entered input has been recorded.
    expect(readerPendingEchoSettled(pending, messages, 1)).toBe(true);
  });

  it("clears on a matching answered question card even when it has a timestamp", () => {
    const pending = {
      text: "Other: reader plus its parser",
      entered: true,
      enteredAt: Date.parse("2026-11-28T10:10:05.000Z"),
    };
    // The question was already present at Enter and is updated in place by its
    // tool_result, so this must not depend on a new array position or clock.
    expect(readerPendingEchoSettled(pending, parsedFixture(), 1)).toBe(true);
  });
});
