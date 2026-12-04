import { memo, useCallback, useEffect, useRef, useState } from "react";
import { Check as CheckIcon, Copy as CopyIcon } from "lucide-react";
import type { TerminalTranscriptMessage } from "@shared/types";
import { cleanReadingCopy } from "@shared/value";
import { MarkdownContent } from "../MarkdownContent";
import { readerMessageLabel } from "./terminal-reader-state";
import { copyTextToClipboard } from "./clipboard";
import { replaceReadingSelectionText } from "./reading-copy";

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
      {message.role === "assistant" ? <MarkdownContent className="terminal-reader-message-text final-answer" markdown={message.text} enableCodeCopy /> : <p className="terminal-reader-message-text">{message.text}</p>}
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
    // Copies clean original markdown source (message.text), not highlighted DOM.
    void copyTextToClipboard(cleanReadingCopy(message.text)).then((ok) => {
      setCopyFeedback(ok ? { key, kind: "ok" } : { key, kind: "error" });
      if (copyFeedbackTimerRef.current !== null) window.clearTimeout(copyFeedbackTimerRef.current);
      copyFeedbackTimerRef.current = window.setTimeout(() => setCopyFeedback(null), 1500);
    });
  }, []);

  if (messages.length === 0) return <p className="terminal-reader-empty">{emptyLabel}</p>;
  const handleSelectionCopy = (event: React.ClipboardEvent<HTMLDivElement>): void => {
    const selection = window.getSelection();
    if (!selection || selection.isCollapsed) return;
    if (!event.currentTarget.contains(selection.anchorNode) || !event.currentTarget.contains(selection.focusNode)) return;
    replaceReadingSelectionText(event, selection.toString());
  };
  // Newest assistant message index — jump target for the done-flash highlight.
  let lastAssistantIndex = -1;
  for (let i = messages.length - 1; i >= 0; i--) {
    if (messages[i]!.role === "assistant") {
      lastAssistantIndex = i;
      break;
    }
  }
  // Row keys must be unique: with a repeated key React keeps the old row in
  // the DOM and never removes it, so stale rows pile up at the bottom and can
  // hide the newest reply until the view is re-mounted (2026-11-30). Ids are
  // unique from the transcript reader; this guards older servers and future
  // providers.
  const seenKeys = new Set<string>();
  return (
    <div className="terminal-reader-conversation" onCopy={handleSelectionCopy}>
      {messages.map((message, index) => {
        let messageKey = message.id ?? `${message.timestamp ?? "message"}-${index}`;
        if (seenKeys.has(messageKey)) messageKey = `${messageKey}#${index}`;
        seenKeys.add(messageKey);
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
