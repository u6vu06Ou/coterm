import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";

// Desktop tabs stay narrow (~174px, capped at 220px) and shrink down to 64px
// when many tabs are open instead of stretching across the entire tray when
// only one or two terminals are open.
const STYLES = readFileSync(
  fileURLToPath(new URL("../../src/renderer/src/styles.css", import.meta.url)),
  "utf8",
);

function ruleBody(selector: string): string {
  const index = STYLES.indexOf(selector + " {");
  expect(index, `missing rule: ${selector}`).toBeGreaterThanOrEqual(0);
  const end = STYLES.indexOf("}", index);
  return STYLES.slice(index + selector.length + 2, end);
}

describe("desktop topbar tab layout", () => {
  it("desktop tabs stay fixed-basis (~174px, max 220px) and shrink down to 64px", () => {
    const body = ruleBody(".topbar-desktop .topbar-switcher-btn.topbar-tab");
    expect(body).toMatch(/flex:\s*0\s+1\s+174px/);
    expect(body).toMatch(/min-width:\s*64px/);
    expect(body).toMatch(/max-width:\s*220px/);
  });

  it("keeps the tray itself able to stretch", () => {
    expect(ruleBody(".topbar-switcher")).toMatch(/flex:\s*1\s+1\s+auto/);
  });

  it("keeps remote tabs sized the same as local tabs", () => {
    const body = ruleBody(".topbar-desktop .remote-terminal-tab");
    expect(body).toMatch(/flex:\s*0\s+1\s+174px/);
    expect(body).toMatch(/min-width:\s*64px/);
    expect(body).toMatch(/max-width:\s*220px/);
  });

  it("keeps the desktop bar a flex-fill / auto grid so the right buttons stay flush", () => {
    expect(ruleBody(".topbar-desktop")).toMatch(
      /grid-template-columns:\s*minmax\(0,\s*1fr\)\s+auto/,
    );
  });

  it("keeps the native window-control reserve on the custom titlebar", () => {
    expect(STYLES).toContain(":root[data-titlebar=\"1\"] .topbar");
    expect(STYLES).toContain("max(138px");
  });
});
