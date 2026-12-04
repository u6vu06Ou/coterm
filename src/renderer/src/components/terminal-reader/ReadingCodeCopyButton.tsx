import { useEffect, useRef, useState } from "react";
import { Check as CheckIcon, Copy as CopyIcon } from "lucide-react";
import { copyTextToClipboard } from "./clipboard";

export function ReadingCodeCopyButton({
  text,
  kind,
}: {
  text: string;
  kind: "inline" | "block";
}): React.JSX.Element {
  const [feedback, setFeedback] = useState<"idle" | "ok" | "error">("idle");
  const timerRef = useRef<number | null>(null);
  const requestRef = useRef(0);
  useEffect(() => () => {
    requestRef.current += 1;
    if (timerRef.current !== null) window.clearTimeout(timerRef.current);
  }, []);

  const label = feedback === "ok" ? "已複製" : feedback === "error" ? "複製失敗" : "複製程式碼";
  return (
    <button
      type="button"
      data-action-id="terminal.reader.copy-code"
      data-code-kind={kind}
      data-copy-state={feedback}
      className="reading-code-copy"
      aria-label={label}
      aria-live="polite"
      title={label}
      disabled={text.length === 0}
      onPointerDown={(event) => event.stopPropagation()}
      onClick={(event) => {
        event.preventDefault();
        event.stopPropagation();
        const request = ++requestRef.current;
        void copyTextToClipboard(text).then((ok) => {
          if (request !== requestRef.current) return;
          setFeedback(ok ? "ok" : "error");
          if (timerRef.current !== null) window.clearTimeout(timerRef.current);
          timerRef.current = window.setTimeout(() => {
            if (request === requestRef.current) setFeedback("idle");
          }, 1500);
        });
      }}
    >
      {feedback === "ok" ? <CheckIcon size={13} aria-hidden /> : feedback === "error" ? <span>複製失敗</span> : <CopyIcon size={13} aria-hidden />}
    </button>
  );
}
