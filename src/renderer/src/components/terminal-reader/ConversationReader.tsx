import { memo, useCallback, useEffect, useRef, useState } from "react";
import { Check as CheckIcon, Copy as CopyIcon } from "lucide-react";
import type { TerminalAskUserQuestionCard, TerminalTranscriptMessage } from "@shared/types";
import { MarkdownContent } from "../MarkdownContent";
import { readerMessageLabel } from "./terminal-reader-state";
import { copyTextToClipboard } from "./clipboard";

function AskUserQuestionContent({ card }: { card: TerminalAskUserQuestionCard }): React.JSX.Element {
  return (
    <div className="terminal-reader-question-card" data-answered={card.answers !== null ? "true" : "false"}>
      <p className="terminal-reader-question-status" role="status">
        {card.answers === null ? "等待你的回答" : "已回答"}
      </p>
      {card.questions.map((question, index) => (
        <section className="terminal-reader-question" key={`${index}-${question.question}`}>
          <div className="terminal-reader-question-header">
            <strong>{question.header || `問題 ${index + 1}`}</strong>
            {question.multiSelect && <span>可多選</span>}
          </div>
          <p className="terminal-reader-question-prompt">{question.question}</p>
          {question.options.length > 0 && (
            <ul className="terminal-reader-question-options">
              {question.options.map((option) => (
                <li key={option.label}>
                  <span className="terminal-reader-question-option-label">{option.label}</span>
                  {option.description && <span className="terminal-reader-question-option-description">{option.description}</span>}
                </li>
              ))}
            </ul>
          )}
          {card.answers !== null && (
            <p className="terminal-reader-question-answer">
              你的回答：{card.answers[question.question] ?? "未提供"}
            </p>
          )}
        </section>
      ))}
    </div>
  );
}

// One message row, memoized: the reader refetches the transcript while it is
// open, and mergeTranscriptMessages keeps unchanged messages reference-stable,
// so an already-on-screen row renders once and never re-runs markdown /
// syntax highlighting again (the re-highlight was the visible color flash on
// every refresh).
const ReaderMessageRow = memo(function ReaderMessageRow({
  message,
  messageKey,
  index,
  feedback,
  isNewestAssistant,
  isActiveSearchHit,
  onCopy,
}: {
  message: TerminalTranscriptMessage;
  messageKey: string;
  index: number;
  feedback: "ok" | "error" | null;
  isNewestAssistant: boolean;
  isActiveSearchHit: boolean;
  onCopy: (message: TerminalTranscriptMessage, key: string) => void;
}): React.JSX.Element {
  const label = readerMessageLabel(message);
  const isSummary = message.kind === "turn_summary";
  return (
    <article
      data-message-index={index}
      data-turn-anchor={message.role === "user" ? index : undefined}
      className={`terminal-reader-message terminal-reader-${message.role} ${isSummary ? "terminal-reader-summary" : ""} ${isNewestAssistant ? "terminal-reader-message-new" : ""} ${isActiveSearchHit ? "terminal-reader-message-search-hit" : ""}`}
    >
      <div className="terminal-reader-message-label">
        <span>{label}</span>
        <button
          type="button"
          data-action-id="terminal.reader.copy-message"
          className="terminal-reader-copy-message"
          aria-label={feedback ? (feedback === "ok" ? "已複製" : "複製失敗") : "複製這段"}
          title="複製這段"
          onPointerDown={(event) => event.stopPropagation()}
          onClick={() => onCopy(message, messageKey)}
        >
          {feedback ? (feedback === "ok" ? <CheckIcon size={14} aria-hidden /> : <span className="terminal-reader-copy-message-failed">複製失敗</span>) : <CopyIcon size={14} aria-hidden />}
        </button>
      </div>
      {message.askUserQuestion ? (
        <AskUserQuestionContent card={message.askUserQuestion} />
      ) : message.role === "assistant" ? (
        <MarkdownContent className="terminal-reader-message-text final-answer" markdown={message.text} />
      ) : (
        <p className="terminal-reader-message-text">{message.text}</p>
      )}
    </article>
  );
});

export function ConversationReader({ messages, emptyLabel, highlightLastAssistant = false, searchHitMessageIndex = null }: { messages: TerminalTranscriptMessage[]; emptyLabel: string; highlightLastAssistant?: boolean; searchHitMessageIndex?: number | null }): React.JSX.Element {
  // Copy feedback per message ("已複製" check / "複製失敗") — one flash, 1.5s.
  const [copyFeedback, setCopyFeedback] = useState<{ key: string; kind: "ok" | "error" } | null>(null);
  const copyFeedbackTimerRef = useRef<number | null>(null);
  useEffect(() => () => {
    if (copyFeedbackTimerRef.current !== null) window.clearTimeout(copyFeedbackTimerRef.current);
  }, []);

  const copyMessage = useCallback((message: TerminalTranscriptMessage, key: string): void => {
    // Copies the message's original markdown source (message.text).
    void copyTextToClipboard(message.text).then((ok) => {
      setCopyFeedback(ok ? { key, kind: "ok" } : { key, kind: "error" });
      if (copyFeedbackTimerRef.current !== null) window.clearTimeout(copyFeedbackTimerRef.current);
      copyFeedbackTimerRef.current = window.setTimeout(() => setCopyFeedback(null), 1500);
    });
  }, []);

  if (messages.length === 0) return <p className="terminal-reader-empty">{emptyLabel}</p>;
  // Newest assistant message index — jump target for the done-flash highlight.
  let lastAssistantIndex = -1;
  for (let i = messages.length - 1; i >= 0; i--) {
    if (messages[i]!.role === "assistant") {
      lastAssistantIndex = i;
      break;
    }
  }
  return (
    <div className="terminal-reader-conversation">
      {messages.map((message, index) => {
        const messageKey = message.id ?? `${message.timestamp ?? "message"}-${index}`;
        // User messages anchor the turn rail's quick-jump ticks.
        const isNewestAssistant = highlightLastAssistant && index === lastAssistantIndex && message.role === "assistant";
        return (
          <ReaderMessageRow
            key={messageKey}
            message={message}
            messageKey={messageKey}
            index={index}
            feedback={copyFeedback !== null && copyFeedback.key === messageKey ? copyFeedback.kind : null}
            isNewestAssistant={isNewestAssistant}
            isActiveSearchHit={searchHitMessageIndex === index}
            onCopy={copyMessage}
          />
        );
      })}
    </div>
  );
}
