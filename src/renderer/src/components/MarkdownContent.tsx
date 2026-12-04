import hljs from "highlight.js/lib/core";
import bash from "highlight.js/lib/languages/bash";
import cpp from "highlight.js/lib/languages/cpp";
import css from "highlight.js/lib/languages/css";
import diff from "highlight.js/lib/languages/diff";
import javascript from "highlight.js/lib/languages/javascript";
import json from "highlight.js/lib/languages/json";
import markdown from "highlight.js/lib/languages/markdown";
import powershell from "highlight.js/lib/languages/powershell";
import python from "highlight.js/lib/languages/python";
import rust from "highlight.js/lib/languages/rust";
import sql from "highlight.js/lib/languages/sql";
import typescript from "highlight.js/lib/languages/typescript";
import xml from "highlight.js/lib/languages/xml";
import yaml from "highlight.js/lib/languages/yaml";
import { memo, useContext, type ComponentPropsWithoutRef } from "react";
import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import {
  ReadingCodeBlockContext,
  readingCodeCopyText,
  readingCodeSource,
} from "./terminal-reader/reading-code-copy";
import { ReadingCodeCopyButton } from "./terminal-reader/ReadingCodeCopyButton";

hljs.registerLanguage("bash", bash);
hljs.registerLanguage("cpp", cpp);
hljs.registerLanguage("css", css);
hljs.registerLanguage("diff", diff);
hljs.registerLanguage("javascript", javascript);
hljs.registerLanguage("json", json);
hljs.registerLanguage("markdown", markdown);
hljs.registerLanguage("powershell", powershell);
hljs.registerLanguage("python", python);
hljs.registerLanguage("rust", rust);
hljs.registerLanguage("sql", sql);
hljs.registerLanguage("typescript", typescript);
hljs.registerLanguage("xml", xml);
hljs.registerLanguage("yaml", yaml);

function ReadingCode({
  className,
  children,
  enableCopy = false,
  ...props
}: ComponentPropsWithoutRef<"code"> & { enableCopy?: boolean }): React.JSX.Element {
  const isBlock = useContext(ReadingCodeBlockContext);
  const language = /language-([\w-]+)/.exec(className ?? "")?.[1];
  const source = readingCodeSource(children);
  const code = language && hljs.getLanguage(language) ? (
    <code
      className={`${className ?? ""} hljs`.trim()}
      {...props}
      dangerouslySetInnerHTML={{
        __html: hljs.highlight(source.replace(/\n$/, ""), {
          language,
          ignoreIllegals: true,
        }).value,
      }}
    />
  ) : (
    <code className={className} {...props}>
      {children}
    </code>
  );
  if (!enableCopy || isBlock) return code;
  return (
    <span className="reading-inline-code">
      {code}
      <ReadingCodeCopyButton text={readingCodeCopyText(children)} kind="inline" />
    </span>
  );
}

function ReadingPre({
  children,
  enableCopy = false,
  ...props
}: ComponentPropsWithoutRef<"pre"> & { enableCopy?: boolean }): React.JSX.Element {
  if (!enableCopy) return <pre {...props}>{children}</pre>;
  return (
    <div className="reading-code-block">
      <pre {...props}>
        <ReadingCodeBlockContext.Provider value={true}>
          {children}
        </ReadingCodeBlockContext.Provider>
      </pre>
      <ReadingCodeCopyButton text={readingCodeCopyText(children)} kind="block" />
    </div>
  );
}

// Memoized: all props are scalar, so a parent re-render (the reader
// polls while open; the elapsed-seconds strip ticks every second) never
// re-runs ReactMarkdown or hljs for content that did not change — that
// re-highlight was the visible color flash on every refresh.
export const MarkdownContent = memo(function MarkdownContent({
  markdown,
  className,
  enableCodeCopy = false,
}: {
  markdown: string;
  className?: string;
  enableCodeCopy?: boolean;
}): React.JSX.Element {
  return (
    <div className={className}>
      <ReactMarkdown
        remarkPlugins={[remarkGfm]}
        components={{
          pre({ node: _node, ...props }) {
            void _node;
            return <ReadingPre {...props} enableCopy={enableCodeCopy} />;
          },
          code({ node: _node, ...props }) {
            void _node;
            return <ReadingCode {...props} enableCopy={enableCodeCopy} />;
          },
        }}
      >
        {markdown}
      </ReactMarkdown>
    </div>
  );
});
