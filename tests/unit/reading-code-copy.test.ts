import React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { MarkdownContent } from "../../src/renderer/src/components/MarkdownContent";
import { readingCodeCopyText } from "../../src/renderer/src/components/terminal-reader/reading-code-copy";

const markdown = "Run `npm run verify   ` now.\n\n```ts\r\nconst answer = 42;   \r\n  console.log(answer);\r\n```";

describe("U3 reading-view code copy", () => {
  it("adds separate controls for inline code and fenced blocks without Markdown markers", () => {
    const html = renderToStaticMarkup(
      React.createElement(MarkdownContent, { markdown, enableCodeCopy: true }),
    );
    expect(html.match(/data-action-id="terminal\.reader\.copy-code"/g)).toHaveLength(2);
    expect(html).toContain('data-code-kind="inline"');
    expect(html).toContain('data-code-kind="block"');
    expect(html).toContain("npm run verify");
    expect(html).toContain("language-ts");
    expect(html).not.toContain("disabled");
    expect(html).not.toContain("```");
  });

  it("cleans parsed code text while preserving genuine indentation and line breaks", () => {
    expect(readingCodeCopyText(React.createElement(
      "code",
      null,
      "\r\nconst answer = 42;   \r\n",
      React.createElement("span", null, "  console.log(answer);  \r\n"),
      "\r\n",
    ))).toBe("const answer = 42;\n  console.log(answer);");
    expect(readingCodeCopyText("npm run verify   ")).toBe("npm run verify");
  });

  it("does not add reader controls to settings or artifact markdown previews", () => {
    const html = renderToStaticMarkup(React.createElement(MarkdownContent, { markdown }));
    expect(html).not.toContain('data-action-id="terminal.reader.copy-code"');
    expect(html).toContain("npm run verify");
    expect(html).toContain("language-ts");
  });
});
