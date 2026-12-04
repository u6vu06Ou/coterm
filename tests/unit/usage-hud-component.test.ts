// @vitest-environment node
import * as React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import type { MessageKey, TranslationVariables } from "../../src/renderer/src/i18n";
import { translate } from "../../src/renderer/src/i18n";
import { UsageBar } from "../../src/renderer/src/components/usage-hud";

const t = (key: MessageKey, vars?: TranslationVariables): string => translate("en-US", key, vars);

function renderBar(
  unavailableReason: "not-logged-in" | "no-usage-data" | "network-unavailable" | "unavailable" | null,
  percent: number | null,
): string {
  return renderToStaticMarkup(React.createElement(UsageBar, {
    labelKey: "usage.hud.claude5h",
    slot: percent === null ? null : {
      percent,
      resetAt: null,
      updatedAt: null,
      source: "claude",
    },
    unavailableReason,
    t,
  }));
}

describe("UsageBar provider availability", () => {
  it("shows -- and a local sign-in explanation even if an old slot remains", () => {
    const html = renderBar("not-logged-in", 88);
    expect(html).toContain('<span class="usage-bar-pct">--</span>');
    expect(html).toContain("the official CLI is not signed in on this PC");
    expect(html).toContain("%USERPROFILE%/.claude");
    expect(html).not.toContain("88%");
  });

  it("distinguishes signed-in-but-no-data from signed out", () => {
    const html = renderBar("no-usage-data", null);
    expect(html).toContain('<span class="usage-bar-pct">--</span>');
    expect(html).toContain("signed in, but the official CLI has not reported usage data");
    expect(html).not.toContain("not signed in");
  });

  it("shows real usage without an unavailable explanation when logged in", () => {
    const html = renderBar(null, 36.4);
    expect(html).toContain('<span class="usage-bar-pct">36%</span>');
    expect(html).toContain("36% used");
    expect(html).not.toContain("not signed in");
  });
});
