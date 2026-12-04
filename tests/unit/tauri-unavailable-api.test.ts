import { afterEach, describe, expect, it, vi } from "vitest";
import {
  createUnavailableTauriApi,
  isTauriRuntime,
  TAURI_API_UNAVAILABLE_MESSAGE,
} from "../../src/renderer/src/api/tauri-unavailable-api";

afterEach(() => vi.unstubAllGlobals());

describe("P1 Tauri renderer fallback", () => {
  it("detects the Tauri runtime without affecting ordinary web development", () => {
    vi.stubGlobal("window", {});
    expect(isTauriRuntime()).toBe(false);
    vi.stubGlobal("window", { __TAURI_INTERNALS__: {} });
    expect(isTauriRuntime()).toBe(true);
  });

  it("rejects business operations explicitly instead of using web RPC", async () => {
    const api = createUnavailableTauriApi();
    expect(api.isBrowser).toBe(false);
    expect(Reflect.get(api, "getPathForFile")).toBeUndefined();
    expect(Reflect.get(api, "pickAttachmentFiles")).toBeUndefined();
    await expect(api.bootstrap()).rejects.toThrow(TAURI_API_UNAVAILABLE_MESSAGE);
    await expect(api.bootstrap()).rejects.toThrow("bootstrap");
  });

  it("returns inert synchronous event subscriptions", () => {
    const api = createUnavailableTauriApi();
    const unsubscribe = api.onEvent(() => undefined);
    expect(unsubscribe).toBeTypeOf("function");
    expect(() => {
      unsubscribe();
      unsubscribe();
    }).not.toThrow();
  });
});
