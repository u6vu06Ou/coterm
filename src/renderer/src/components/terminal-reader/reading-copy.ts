import { cleanReadingCopy } from "@shared/value";

/** The small native ClipboardEvent surface needed by the reader copy handler. */
export interface ReadingClipboardEvent {
  clipboardData: Pick<DataTransfer, "setData"> | null;
  preventDefault(): void;
  stopPropagation(): void;
}

/**
 * CSS/wrapped DOM selections already contain logical line breaks only. Clean
 * their padding and outer newlines before the browser's default writer runs.
 */
export function replaceReadingSelectionText(event: ReadingClipboardEvent, selectedText: string): boolean {
  if (!event.clipboardData || selectedText.length === 0) return false;
  event.clipboardData.setData("text/plain", cleanReadingCopy(selectedText));
  event.preventDefault();
  event.stopPropagation();
  return true;
}
