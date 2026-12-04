import { createContext, isValidElement, type ReactNode } from "react";
import { cleanReadingCopy } from "@shared/value";

/** Set only around the code child of a fenced block, never around inline code. */
export const ReadingCodeBlockContext = createContext(false);

/** Recover source text from ReactMarkdown children, never highlighted HTML. */
export function readingCodeSource(children: ReactNode): string {
  if (typeof children === "string") return children;
  if (typeof children === "number" || typeof children === "bigint") return children.toString();
  if (Array.isArray(children)) return children.map(readingCodeSource).join("");
  if (isValidElement<{ children?: ReactNode }>(children)) return readingCodeSource(children.props.children);
  return "";
}

export function readingCodeCopyText(children: ReactNode): string {
  return cleanReadingCopy(readingCodeSource(children));
}
