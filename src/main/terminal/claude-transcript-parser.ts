import type {
  TerminalAskUserQuestion,
  TerminalAskUserQuestionCard,
  TerminalTranscriptMessage,
} from "@shared/types";
import { asRecord, textValue } from "@shared/value";

const ASK_USER_ANSWER_PREFIX = "User has answered your questions:";

export function parseClaudeTranscriptRecord(record: unknown, index = 0): TerminalTranscriptMessage | null {
  if (!record || typeof record !== "object") return null;
  const value = record as Record<string, unknown>;
  // Structural noise markers (verified against real ~/.claude/projects
  // transcripts): subagent sidechains are isSidechain:true / separate
  // subagents/*.jsonl files. AskUserQuestion results are the one useful
  // toolUseResult exception: they complete the question card shown by the reader.
  if (value.isSidechain === true || value.isMeta === true) return null;
  if (typeof value.agentId === "string" && value.agentId) return null;
  const message = value.message;
  if (!message || typeof message !== "object") return null;
  const body = message as Record<string, unknown>;
  if (body.role !== "user" && body.role !== "assistant") return null;

  if (body.role === "assistant") {
    const questionBlock = contentBlocks(body.content).find((block) =>
      block.type === "tool_use" && block.name === "AskUserQuestion" && textValue(block.id));
    if (questionBlock) {
      const questions = parseQuestions(asRecord(questionBlock.input).questions);
      if (questions.length > 0) {
        return questionMessage(value, index, textValue(questionBlock.id), questions, null);
      }
    }
  } else {
    const result = parseAskUserQuestionResult(value, body, index);
    if (result) return result;
  }

  // Other tool-result echoes and meta records are neither human-typed text nor
  // a main-agent reply, so drop them before looking at content.
  if (value.toolUseResult != null) return null;
  const text = extractText(body.content);
  if (!text || (body.role === "user" && isCliInjectedUserText(text))) return null;
  return {
    id: `claude-${index}`,
    role: body.role,
    kind: "message",
    text,
    timestamp: typeof value.timestamp === "string" ? value.timestamp : null,
    provider: "claude",
    model: typeof value.model === "string" ? value.model : null,
    ...(body.role === "assistant" && body.stop_reason === "end_turn" ? { endsTurn: true } : {}),
  };
}

/**
 * Join a question's tool_use and tool_result into one stable card. The cache
 * stays append-only; this small fold runs over its bounded message list so an
 * answer updates the original card instead of adding a second bubble.
 */
export function reconcileClaudeAskUserQuestions(
  records: Array<TerminalTranscriptMessage | null>,
): TerminalTranscriptMessage[] {
  const messages: TerminalTranscriptMessage[] = [];
  const cardsByToolUseId = new Map<string, number>();
  for (const message of records) {
    if (!message) continue;
    const incoming = message.askUserQuestion;
    if (message.kind !== "ask_user_question" || !incoming) {
      messages.push(message);
      continue;
    }
    const existingIndex = cardsByToolUseId.get(incoming.toolUseId);
    if (existingIndex === undefined) {
      cardsByToolUseId.set(incoming.toolUseId, messages.length);
      if (incoming.questions.length === 0 && incoming.answers !== null) {
        // The original tool_use may already be outside the bounded cache;
        // answer keys still provide a useful answered card in that case.
        const questions = Object.keys(incoming.answers).map((question) => ({
          question,
          header: "",
          multiSelect: false,
          options: [],
        }));
        const card = { ...incoming, questions };
        messages.push({ ...message, text: formatAskUserQuestionText(card), askUserQuestion: card });
      } else {
        messages.push(message);
      }
      continue;
    }
    const previous = messages[existingIndex]!;
    const current = previous.askUserQuestion!;
    const answers = incoming.answers ?? current.answers;
    const questions = incoming.questions.length > 0 ? incoming.questions : current.questions;
    const card = { toolUseId: current.toolUseId, questions, answers };
    messages[existingIndex] = {
      ...previous,
      // The answer's timestamp lets the phone's pending-enter echo know that
      // this tool_result arrived after the user pressed Enter.
      timestamp: incoming.answers ? message.timestamp ?? previous.timestamp : previous.timestamp,
      text: formatAskUserQuestionText(card),
      askUserQuestion: card,
    };
  }
  return messages;
}

function parseAskUserQuestionResult(
  value: Record<string, unknown>,
  body: Record<string, unknown>,
  index: number,
): TerminalTranscriptMessage | null {
  const structured = asRecord(value.toolUseResult);
  const structuredAnswers = parseAnswers(structured.answers);
  const resultBlock = contentBlocks(body.content).find((block) => {
    if (block.type !== "tool_result" || !textValue(block.tool_use_id)) return false;
    const text = extractText(block.content);
    return structuredAnswers !== null || text.includes(ASK_USER_ANSWER_PREFIX);
  });
  if (!resultBlock) return null;
  const textAnswers = parseAnswerText(extractText(resultBlock.content));
  if (structuredAnswers === null && textAnswers === null) return null;
  const answers = structuredAnswers ?? textAnswers ?? {};
  const questions = parseQuestions(structured.questions);
  return questionMessage(value, index, textValue(resultBlock.tool_use_id), questions, answers);
}

function questionMessage(
  value: Record<string, unknown>,
  index: number,
  toolUseId: string,
  questions: TerminalAskUserQuestion[],
  answers: Record<string, string> | null,
): TerminalTranscriptMessage {
  const askUserQuestion = { toolUseId, questions, answers };
  return {
    id: `claude-${index}`,
    role: "assistant",
    kind: "ask_user_question",
    text: formatAskUserQuestionText(askUserQuestion),
    timestamp: typeof value.timestamp === "string" ? value.timestamp : null,
    provider: "claude",
    model: typeof value.model === "string" ? value.model : null,
    askUserQuestion,
  };
}

function parseQuestions(value: unknown): TerminalAskUserQuestion[] {
  if (!Array.isArray(value)) return [];
  return value.flatMap((item) => {
    const question = asRecord(item);
    const text = textValue(question.question).trim();
    if (!text) return [];
    const options = Array.isArray(question.options)
      ? question.options.flatMap((option) => {
          const value = asRecord(option);
          const label = textValue(value.label).trim();
          return label ? [{ label, description: textValue(value.description).trim() }] : [];
        })
      : [];
    return [{
      question: text,
      header: textValue(question.header).trim(),
      multiSelect: question.multiSelect === true,
      options,
    }];
  });
}

function parseAnswers(value: unknown): Record<string, string> | null {
  if (!value || typeof value !== "object" || Array.isArray(value)) return null;
  const answers: Record<string, string> = {};
  for (const [question, answer] of Object.entries(value)) {
    if (Array.isArray(answer)) {
      answers[question] = answer.map((item) => textValue(item)).filter(Boolean).join(", ");
    } else {
      const text = textValue(answer);
      if (text) answers[question] = text;
    }
  }
  return answers;
}

// Claude writes each half of the answer as a JSON-style quoted string:
// "Question?"="Answer", "Other question?"="Other: free text".
function parseAnswerText(text: string): Record<string, string> | null {
  if (!text.includes(ASK_USER_ANSWER_PREFIX)) return null;
  const answers: Record<string, string> = {};
  const pair = /"((?:\\.|[^"\\])*)"\s*=\s*"((?:\\.|[^"\\])*)"/gu;
  for (let match = pair.exec(text); match; match = pair.exec(text)) {
    try {
      const question = JSON.parse(`"${match[1]}"`) as unknown;
      const answer = JSON.parse(`"${match[2]}"`) as unknown;
      if (typeof question === "string" && typeof answer === "string") answers[question] = answer;
    } catch {
      // Ignore one malformed pair while retaining the other valid answers.
    }
  }
  return answers;
}

function formatAskUserQuestionText(card: TerminalAskUserQuestionCard): string {
  const parts: string[] = [card.answers === null ? "等待你的回答" : "已回答"];
  for (const question of card.questions) {
    parts.push(`${question.header ? `${question.header}: ` : ""}${question.question}`);
    for (const option of question.options) {
      parts.push(`- ${option.label}${option.description ? ` — ${option.description}` : ""}`);
    }
    if (card.answers !== null) parts.push(`你的回答：${card.answers[question.question] ?? "未提供"}`);
  }
  return parts.join("\n");
}

function contentBlocks(content: unknown): Array<Record<string, unknown>> {
  return Array.isArray(content) ? content.map((item) => asRecord(item)) : [];
}

function extractText(content: unknown): string {
  if (typeof content === "string") return content.trim();
  if (!Array.isArray(content)) return "";
  return content.flatMap((item) => {
    if (!item || typeof item !== "object") return [];
    const block = item as Record<string, unknown>;
    return block.type === "text" && typeof block.text === "string" ? [block.text] : [];
  }).join("\n").trim();
}

// The Claude CLI injects several pseudo-user records into the transcript that
// are not the user's instructions (tool stdout, command metadata, caveat
// banners, and — in multi-agent sessions — task notifications, teammate and
// cross-session messages delivered as unflagged user-role text). The
// conversation reader is for reviewing what the user typed and what the
// agent concluded — drop these so they don't pollute the user side.
const CLI_INJECTED_USER_PREFIXES = [
  "<system-reminder>",
  "<local-command-stdout>",
  "<command-name>",
  "<command-message>",
  "<command-args>",
  "<bash-input>",
  "<bash-stdout>",
  "<task-notification",
  "<teammate-message",
  "<cross-session-message",
  // Agent-team reports arrive wrapped with this lead-in line before the
  // <teammate-message> tag (seen 2026-10-09), so the tag prefix alone misses them.
  "Another Claude session sent a message:",
  "Caveat:",
  // Compact/resume continuations are injected into the transcript as user
  // text; the dip continues the conversation, it is not what the user typed.
  "This session is being continued from a previous conversation",
];

function isCliInjectedUserText(text: string): boolean {
  const trimmed = text.trimStart();
  return CLI_INJECTED_USER_PREFIXES.some((prefix) => trimmed.startsWith(prefix));
}
