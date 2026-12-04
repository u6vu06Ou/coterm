import { describe, expect, it } from "vitest";
import { errorText } from "../../src/renderer/src/error-text";

// Tauri invoke rejects with a serialized plain object; these cases pin the
// message extraction so a rejection never renders "[object Object]".
describe("errorText", () => {
  it("returns Error.message", () => {
    expect(errorText(new Error("boom"))).toBe("boom");
  });

  it("returns a string as-is", () => {
    expect(errorText("plain failure")).toBe("plain failure");
  });

  it("prefers a string message field", () => {
    expect(errorText({ message: "from message" })).toBe("from message");
  });

  it("prefers message over code on a {code, message} rejection", () => {
    expect(errorText({ code: "E_FAIL", message: "from coded" })).toBe("from coded");
  });

  it("returns a string error field", () => {
    expect(errorText({ error: "from error" })).toBe("from error");
  });

  it("returns the message of a nested error object", () => {
    expect(errorText({ error: { message: "nested" } })).toBe("nested");
  });

  it("JSON-dumps an arbitrary object", () => {
    expect(errorText({ code: "E_X", detail: 7 })).toBe('{"code":"E_X","detail":7}');
  });

  it("falls back to String() for null and undefined", () => {
    expect(errorText(null)).toBe("null");
    expect(errorText(undefined)).toBe("undefined");
  });

  it("keeps String() fallback for an empty object", () => {
    expect(errorText({})).toBe("{}");
  });

  it("survives a circular object without throwing", () => {
    const circular: Record<string, unknown> = { code: "E_C" };
    circular.self = circular;
    expect(() => errorText(circular)).not.toThrow();
  });

  it("does not render [object Object] for a rejection-shaped object", () => {
    expect(errorText({ code: "E", message: "x" })).not.toContain("[object Object]");
  });
});
