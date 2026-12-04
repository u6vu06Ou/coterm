import { describe, expect, it } from "vitest";
import { LIVE_PROXY_MODEL_IDS, MODEL_FAMILIES, isRetiredModel, resolveModelFamily } from "../../src/shared/model-families";
import type { AgentOption } from "../../src/shared/types";
import { deriveAgentOptions, pickerBackendGroups } from "../../src/shared/agent-options";

// 9/16 lesson (test #107/#108): assertions import the same function the product
// uses. These tests check the table's INVARIANTS and the historical spellings
// that caused the bug, not a hand-copied row list.

describe("model family table", () => {
  it("never maps one spelling into two backends", () => {
    const seen = new Map<string, string>();
    for (const family of MODEL_FAMILIES) {
      for (const alias of new Set([...family.aliases, family.canonical])) {
        const key = alias.trim().toLowerCase();
        const owner = seen.get(key);
        expect(owner, `${key} claimed by ${owner} and ${family.canonical}`).toBeUndefined();
        seen.set(key, family.canonical);
      }
    }
  });

  it("folds every my-glm-flash spelling onto one backend", () => {
    for (const spelling of [
      "my-glm-flash",
      "my-glm-flash",
      "my-glm",
    ]) {
      expect(resolveModelFamily(spelling).canonical, spelling).toBe("my-glm-flash");
    }
    expect(resolveModelFamily("claude-sonnet-4-6").canonical).toBe("my-glm-flash");
    expect(resolveModelFamily("claude-opus-4-20250514").canonical).toBe("my-glm-flash");
  });

  it("keeps the uncensored checkpoint apart from plain Qwen", () => {
    expect(resolveModelFamily("claude-haiku-4-5-20251001").canonical).toBe("my-qwen-freeform");
    expect(resolveModelFamily("my-qwen-freeform").canonical).toBe("my-qwen-freeform");
    expect(resolveModelFamily("claude-3-5-sonnet-latest").canonical).toBe("my-qwen");
  });

  it("reads my-ds-alt as the live DeepSeek, and the old id as retired", () => {
    expect(resolveModelFamily("my-ds-alt").canonical).toBe("my-ds-flash");
    expect(resolveModelFamily("my-ds").canonical).toBe("my-ds-flash");
    expect(isRetiredModel("my-ds-legacy")).toBe(true);
  });

  it("pins every permanently retired name", () => {
    for (const name of ["my-glm-max", "my-glm-max", "my-glm-legacy", "my-legacy-model", "my-legacy-model", "my-legacy-hy", "my-qwen-27b"]) {
      expect(isRetiredModel(name), name).toBe(true);
    }
    for (const name of ["my-glm-flash", "my-qwen", "my-kimi", "my-ds"]) {
      expect(isRetiredModel(name), name).toBe(false);
    }
  });

  it("keeps every live proxy alias out of the retired guard", () => {
    for (const model of LIVE_PROXY_MODEL_IDS) {
      expect(isRetiredModel(model), model).toBe(false);
    }
    expect(isRetiredModel("my-glm-flash")).toBe(false);
    expect(resolveModelFamily("my-ds-flash").canonical).toBe("my-ds");
  });

  it("gives an unlisted model its own backend instead of merging it", () => {
    const resolved = resolveModelFamily("brand-new-model");
    expect(resolved.canonical).toBe("brand-new-model");
    expect(resolved.family).toBeNull();
    expect(resolved.retired).toBe(false);
  });
});

describe("picker backend grouping", () => {
  it("renders one row per live built-in backend and drops retired entries", () => {
    const rows = pickerBackendGroups(deriveAgentOptions());
    const keys = rows.map((row) => row.key);
    expect(keys).toEqual(["my-glm-flash", "my-qwen", "my-qwen-freeform", "my-kimi", "my-ds"]);
    expect(new Set(keys).size).toBe(keys.length);
    const glm = rows.find((row) => row.key === "my-glm-flash");
    expect(glm?.members.map((member) => member.harness)).toEqual(["claude", "codex"]);
    expect(rows.some((row) => row.retired || row.key === "my-glm-max" || row.key === "gemini")).toBe(false);
  });

  it("folds built-ins and user-registered spellings into one live Kimi row", () => {
    const rows = pickerBackendGroups(
      deriveAgentOptions({
        "claude-k1": { local: true, env: {}, label: "E2E Kimi Claude", model: "my-kimi" },
        "codex-k1": { local: true, env: {}, label: "E2E Kimi Codex", model: "my-kimi" },
      }),
    );
    const kimi = rows.filter((row) => row.key === "my-kimi");
    expect(kimi).toHaveLength(1);
    expect(kimi[0]?.members.map((member) => member.id)).toEqual(["claude-local-kimi", "codex-local-kimi"]);
  });

  it("drops retired profiles and keeps explicit external custom models alone", () => {
    const rows = pickerBackendGroups([
      ...deriveAgentOptions(),
      { id: "claude-old", label: "舊模型", local: true, harness: "claude", model: "my-glm-max" },
      { id: "claude-new", label: "新模型", local: true, harness: "claude", model: "brand-new-model" },
    ] as unknown as AgentOption[]);
    expect(rows.some((row) => row.key === "my-glm-max" || row.retired)).toBe(false);
    expect(rows.map((row) => row.key)).toContain("brand-new-model");
    const qwen = rows.find((row) => row.key === "my-qwen");
    expect(qwen?.members.map((member) => member.id)).not.toContain("claude-local-long");
    expect(qwen?.aliases).not.toContain("claude-3-5-sonnet-latest");
  });

  it("prefers the claude harness as the row's own click target", () => {
    const glm = pickerBackendGroups(deriveAgentOptions()).find((row) => row.key === "my-glm-flash");
    expect(glm?.primaryId).toBe("claude-local-main");
  });
});
