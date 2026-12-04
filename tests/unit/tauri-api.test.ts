import { afterEach, describe, expect, it, vi } from "vitest";
import { createTauriApi, type TauriAdapterTransport, type TauriListen } from "@renderer/api/tauri-api";

describe("Tauri desktop adapter", () => {
  afterEach(() => { vi.restoreAllMocks(); });

  it("uses fixed wire commands and keeps the raw transport private", async () => {
    const calls: Array<{ command: string; args: unknown }> = [];
    const transport: TauriAdapterTransport = {
      invoke: async <T>(command: string, args?: unknown): Promise<T> => {
        calls.push({ command, args });
        return {} as T;
      },
      listen: vi.fn(async () => () => undefined) as TauriListen,
    };
    const api = createTauriApi(transport);

    await api.getSettings();
    await api.renameConversation({ conversationId: "conversation-1", name: "Ported" });
    await api.writeTerminal({ terminalId: "terminal-1", data: "x" });
    await api.pickAttachmentFiles?.();

    expect(calls).toEqual([
      { command: "settings:get", args: undefined },
      { command: "conversations:rename", args: { input: { conversationId: "conversation-1", name: "Ported" } } },
      { command: "terminal:write", args: { input: { terminalId: "terminal-1", data: "x" } } },
      { command: "workspace:pick-files", args: undefined },
    ]);
    expect(api).not.toHaveProperty("invoke");
    expect(api).not.toHaveProperty("listen");
    expect(api.pickAttachmentFiles).toBeTypeOf("function");
  });

  it("delivers terminal events and follows the async unlisten race", async () => {
    let listener: ((event: { payload: { terminalId: string; data: string } }) => void) | undefined;
    let resolveRegistration: ((unlisten: () => void) => void) | undefined;
    const unlisten = vi.fn();
    const listen: TauriListen = async <T>(_event: string, handler: (event: { payload: T }) => void) => {
      listener = handler as (event: { payload: { terminalId: string; data: string } }) => void;
      return new Promise<() => void>((resolve) => { resolveRegistration = resolve; });
    };
    const transport: TauriAdapterTransport = {
      invoke: vi.fn() as TauriAdapterTransport["invoke"],
      listen,
    };
    const callback = vi.fn();
    const api = createTauriApi(transport);
    const unsubscribe = api.onTerminalData(callback);
    listener?.({ payload: { terminalId: "terminal-1", data: "live" } });
    expect(callback).toHaveBeenCalledWith({ terminalId: "terminal-1", data: "live" });

    unsubscribe();
    listener?.({ payload: { terminalId: "terminal-1", data: "late" } });
    resolveRegistration?.(unlisten);
    await vi.waitFor(() => { expect(unlisten).toHaveBeenCalledOnce(); });
    expect(callback).toHaveBeenCalledOnce();
  });

  it("keeps a failed event registration inert and reports the reason", async () => {
    const failure = new Error("event permission denied");
    const consoleError = vi.spyOn(console, "error").mockImplementation(() => undefined);
    const transport: TauriAdapterTransport = {
      invoke: vi.fn() as TauriAdapterTransport["invoke"],
      listen: vi.fn(async () => { throw failure; }) as TauriListen,
    };
    const unsubscribe = createTauriApi(transport).onTerminalData(vi.fn());
    await vi.waitFor(() => {
      expect(consoleError).toHaveBeenCalledWith(
        "Coterm could not subscribe to desktop event: terminal:data",
        failure,
      );
    });
    expect(() => unsubscribe()).not.toThrow();
    consoleError.mockRestore();
  });
});
