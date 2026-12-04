import { readFileSync, readdirSync, statSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it, vi } from "vitest";
import { IPC, type AiTerminalApi } from "../../src/shared/ipc";
import { createBrowserApi } from "../../src/renderer/src/api/browser-api";
import {
  createTauriApi,
  type TauriAdapterTransport,
} from "../../src/renderer/src/api/tauri-api";

function mockTauriTransport() {
  const invoke = vi.fn().mockResolvedValue(undefined);
  const listen = vi.fn().mockResolvedValue(vi.fn());
  return {
    invoke,
    listen,
    transport: { invoke, listen } as unknown as TauriAdapterTransport,
  };
}

describe("browser API", () => {
  it("calls the allowlisted RPC endpoint and returns its result", async () => {
    const fetch = vi.fn().mockResolvedValue(new Response(JSON.stringify({
      ok: true, result: { projects: [], conversations: [], appVersion: "1.0.0" },
    }), { status: 200, headers: { "content-type": "application/json" } }));
    const api = createBrowserApi({ fetch });
    await expect(api.bootstrap()).resolves.toMatchObject({ appVersion: "1.0.0" });
    expect(fetch).toHaveBeenCalledWith("/api/rpc", expect.objectContaining({
      method: "POST",
      body: JSON.stringify({ method: "bootstrap", args: [] }),
    }));
  });

  it("keeps native file-path helpers out of browser RPC", () => {
    const fetch = vi.fn();
    const api = createBrowserApi({ fetch });
    expect(Reflect.get(api, "getPathForFile")).toBeUndefined();
    expect(Reflect.get(api, "pickAttachmentFiles")).toBeUndefined();
    expect(fetch).not.toHaveBeenCalled();
  });

  it("reports the server's safe error", async () => {
    const fetch = vi.fn().mockResolvedValue(new Response(
      JSON.stringify({ ok: false, error: "Access authentication required." }),
      { status: 401, headers: { "content-type": "application/json" } },
    ));
    const api = createBrowserApi({ fetch });
    await expect(api.bootstrap()).rejects.toThrow("Access authentication required.");
  });

  it("returns the updated conversation from the summary RPC", async () => {
    const conversationId = "11111111-1111-4111-8111-111111111111";
    const updated = {
      id: conversationId,
      projectId: "22222222-2222-4222-8222-222222222222",
      name: "Updated summary name",
      activeProvider: "claude-local-main",
      archived: false,
      summary: {
        brief: "Brief", longTermGoal: "Goal", recentSummary: "Recent",
        updatedAt: "2026-06-21T01:02:03.000Z", partial: true,
      },
      createdAt: "2026-06-20T00:00:00.000Z",
      updatedAt: "2026-06-21T01:02:03.000Z",
    };
    const fetch = vi.fn().mockResolvedValue(new Response(JSON.stringify({ ok: true, result: updated }), {
      status: 200, headers: { "content-type": "application/json" },
    }));
    const api = createBrowserApi({ fetch });

    await expect(api.summarizeConversation({ conversationId })).resolves.toEqual(updated);
    expect(fetch).toHaveBeenCalledWith("/api/rpc", expect.objectContaining({
      body: JSON.stringify({ method: "summarizeConversation", args: [{ conversationId }] }),
    }));
  });

  it("allows remote pane RPC over web auth but never sends machine administration", async () => {
    const fetch = vi.fn()
      .mockResolvedValueOnce(new Response(JSON.stringify({ ok: true, result: [{ id: "server-a", name: "My Server", status: "connected" }] }), { status: 200 }))
      .mockResolvedValueOnce(new Response(JSON.stringify({ ok: true, result: { id: "pty-1", machineId: "server-a", title: "bash", desktop: false, alive: true, cols: 100, rows: 30 } }), { status: 200 }));
    const api = createBrowserApi({ fetch });

    await expect(api.remote.listMachines()).resolves.toMatchObject([{ id: "server-a" }]);
    await expect(api.remote.openTerminal("server-a", { cols: 100, rows: 30 })).resolves.toMatchObject({ id: "pty-1" });
    expect(fetch.mock.calls.map(([, init]) => JSON.parse(String(init?.body)).method)).toEqual([
      "remoteListMachines",
      "remoteOpenTerminal",
    ]);
    expect(JSON.parse(String(fetch.mock.calls[1]?.[1]?.body)).args).toEqual([{ machineId: "server-a", cols: 100, rows: 30 }]);

    fetch.mockClear();
    await expect(api.remote.addMachine({ name: "bad", sshAlias: "bad", code: "ABCD2345" })).rejects.toThrow("not supported");
    await expect(api.remote.removeMachine("server-a")).rejects.toThrow("not supported");
    await expect(api.remote.pairHost()).rejects.toThrow("not supported");
    expect(fetch).not.toHaveBeenCalled();
  });

  it("encodes remoteWriteTerminal with the remote ids and input payload expected by the desktop bridge", async () => {
    const fetch = vi.fn().mockResolvedValue(new Response(JSON.stringify({ ok: true, result: null }), { status: 200 }));
    const api = createBrowserApi({ fetch });

    await api.remote.write("server-a", "pty-1", "echo hi\r");

    expect(JSON.parse(String(fetch.mock.calls[0]?.[1]?.body))).toEqual({
      method: "remoteWriteTerminal",
      args: [{ machineId: "server-a", terminalId: "pty-1", data: "echo hi\r" }],
    });
  });

  it("routes live remote machine status and terminal-opened events to the shared store API", () => {
    const socket = {
      onmessage: null as ((event: MessageEvent) => void) | null,
      onclose: null as (() => void) | null,
      close: vi.fn(),
    };
    const api = createBrowserApi({
      fetch: vi.fn(),
      createSocket: () => socket as unknown as WebSocket,
    });
    const machineListener = vi.fn();
    const openedListener = vi.fn();
    const unsubscribeMachine = api.remote.onMachineStatus(machineListener);
    const unsubscribeOpened = api.remote.onTerminalOpened(openedListener);
    const machine = { id: "server-a", status: "offline", lastError: "tunnel down" };
    const terminal = { id: "pty-1", machineId: "server-a", title: "bash" };

    socket.onmessage?.({ data: JSON.stringify({ type: "remoteMachineStatus", payload: machine }) } as MessageEvent);
    socket.onmessage?.({ data: JSON.stringify({ type: "remoteTerminalOpened", payload: terminal }) } as MessageEvent);

    expect(machineListener).toHaveBeenCalledWith(machine);
    expect(openedListener).toHaveBeenCalledWith(terminal);
    unsubscribeMachine();
    unsubscribeOpened();
  });

  it("routes terminalCommand WebSocket events without falling through to RPC", () => {
    const socket = {
      onmessage: null as ((event: MessageEvent) => void) | null,
      onclose: null as (() => void) | null,
      close: vi.fn(),
    };
    const fetch = vi.fn();
    const api = createBrowserApi({
      fetch,
      createSocket: () => socket as unknown as WebSocket,
    });
    const listener = vi.fn();
    const unsubscribe = api.onTerminalCommand(listener);
    const payload = { terminalId: "t1", projectId: "p1", result: { exitCode: 0 } };

    socket.onmessage?.({ data: JSON.stringify({ type: "terminalCommand", payload }) } as MessageEvent);

    expect(listener).toHaveBeenCalledWith(payload);
    expect(fetch).not.toHaveBeenCalled();
    unsubscribe();
    expect(socket.close).toHaveBeenCalledOnce();
  });
});

describe("Tauri API", () => {
  it("wraps fixed commands and scalar arguments without browser RPC", async () => {
    const { invoke, transport } = mockTauriTransport();
    const api = createTauriApi(transport);

    await api.listEvents("conversation-1");
    await api.openInAgentBrowser("https://example.com");
    await api.resizeTerminal({ terminalId: "terminal-1", cols: 120, rows: 40 });

    expect(invoke.mock.calls).toEqual([
      [IPC.conversationsEvents, { conversationId: "conversation-1" }],
      [IPC.browserOpenInAgent, { target: "https://example.com" }],
      [IPC.terminalResize, { input: { terminalId: "terminal-1", cols: 120, rows: 40 } }],
    ]);
    expect(api.isBrowser).toBeUndefined();
    expect("getPathForFile" in api).toBe(false);
    expect(api.pickAttachmentFiles).toBeTypeOf("function");
  });

  it("normalizes optional browser creation input and propagates invoke errors", async () => {
    const { invoke, transport } = mockTauriTransport();
    const api = createTauriApi(transport);

    await api.createBrowserSession();
    expect(invoke).toHaveBeenCalledWith(IPC.browserSessionCreate, { input: {} });

    const failure = new Error("safe backend error");
    invoke.mockRejectedValueOnce(failure);
    await expect(api.bootstrap()).rejects.toBe(failure);
  });

  it("encodes voice bytes for Tauri JSON IPC while preserving the public API", async () => {
    const { invoke, transport } = mockTauriTransport();
    const api = createTauriApi(transport);
    const audio = Uint8Array.from([1, 2, 3]).buffer;
    invoke.mockResolvedValueOnce({ text: "ok" });

    await api.transcribeVoice({ audio, mimeType: "audio/webm", lang: "zh-TW" });

    expect(invoke).toHaveBeenCalledWith(IPC.voiceTranscribe, {
      audioBase64: "AQID",
      mimeType: "audio/webm",
      lang: "zh-TW",
    });

    invoke.mockRejectedValueOnce({
      error: {
        code: "VOICE_TRANSCRIBE_FAILED",
        message: "VOICE_NO_SERVER: no speech-to-text server configured",
      },
    });
    await expect(
      api.transcribeVoice({ audio, mimeType: "audio/webm", lang: "zh-TW" }),
    ).rejects.toThrow("VOICE_NO_SERVER: no speech-to-text server configured");

    invoke.mockResolvedValueOnce(null);
    await expect(
      api.transcribeVoice({ audio, mimeType: "audio/webm", lang: "zh-TW" }),
    ).rejects.toThrow("Invalid voice transcription response.");
  });

  it("validates artifact responses like the Electron preload", async () => {
    const { invoke, transport } = mockTauriTransport();
    const api = createTauriApi(transport);
    const preview = {
      kind: "text",
      mimeType: "text/plain",
      path: "/workspace/answer.txt",
      size: 6,
      text: "answer",
    };
    invoke.mockResolvedValueOnce(preview);

    await expect(api.readArtifact({ projectId: "project-1", path: preview.path })).resolves.toEqual(preview);

    invoke.mockResolvedValueOnce({ ...preview, kind: "image", dataUrl: undefined });
    await expect(api.readArtifact({ projectId: "project-1", path: preview.path })).rejects.toThrow(
      "Artifact preview content is missing.",
    );
  });

  it("relaunches only after a valid non-empty backup restore", async () => {
    const { invoke, transport } = mockTauriTransport();
    const api = createTauriApi(transport);
    invoke.mockResolvedValueOnce("/backup/coterm.sqlite");

    await expect(api.restoreBackup()).resolves.toBe("/backup/coterm.sqlite");
    expect(invoke.mock.calls).toEqual([
      [IPC.backupRestore, undefined],
      [IPC.backupRestoreRelaunch, undefined],
    ]);

    invoke.mockClear();
    invoke.mockResolvedValueOnce(null);
    await expect(api.restoreBackup()).resolves.toBeNull();
    expect(invoke).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledWith(IPC.backupRestore, undefined);

    invoke.mockResolvedValueOnce({ invalid: true });
    await expect(api.restoreBackup()).rejects.toThrow("Invalid backup restore response.");
  });

  it("subscribes to all thirteen exact event channels and cleans up idempotently", async () => {
    const { listen, transport } = mockTauriTransport();
    const handlers = new Map<string, (event: { payload: unknown }) => void>();
    const disposers: Array<ReturnType<typeof vi.fn>> = [];
    listen.mockImplementation(async (channel: string, handler: (event: { payload: unknown }) => void) => {
      handlers.set(channel, handler);
      const dispose = vi.fn();
      disposers.push(dispose);
      return dispose;
    });
    const api = createTauriApi(transport);
    const cases: Array<[keyof AiTerminalApi, string]> = [
      ["onEvent", IPC.event],
      ["onTerminalData", IPC.terminalData],
      ["onTerminalExit", IPC.terminalExit],
      ["onTerminalListChanged", IPC.terminalListChanged],
      ["onTerminalGeometryChanged", IPC.terminalGeometryChanged],
      ["onTerminalCommand", IPC.terminalCommandFinished],
      ["onPtyStateChanged", IPC.ptyStateChanged],
      ["onAttentionChanged", IPC.attentionChanged],
      ["onUsageChanged", IPC.usageChanged],
      ["onBrowserArtifactSaved", IPC.browserArtifactSaved],
      ["onAgentApiWorldChanged", IPC.agentapiWorldChanged],
      ["onDockLayout", IPC.dockLayoutChanged],
      ["onProfilesChanged", IPC.profilesChanged],
    ];
    const callbacks: Array<ReturnType<typeof vi.fn>> = [];
    const cleanups = cases.map(([method]) => {
      const callback = vi.fn();
      callbacks.push(callback);
      const subscribe = api[method] as unknown as (callback: (payload: unknown) => void) => () => void;
      return subscribe(callback);
    });

    expect(listen.mock.calls.map(([channel]) => channel)).toEqual(cases.map(([, channel]) => channel));
    for (const [index, [, channel]] of cases.entries()) {
      const payload = { index };
      handlers.get(channel)?.({ payload });
      expect(callbacks[index]).toHaveBeenCalledWith(payload);
    }

    await Promise.resolve();
    for (const cleanup of cleanups) {
      cleanup();
      cleanup();
    }
    expect(disposers).toHaveLength(13);
    for (const dispose of disposers) expect(dispose).toHaveBeenCalledOnce();
  });

  it("delivers events during registration and disposes a late registration after unsubscribe", async () => {
    const { listen, transport } = mockTauriTransport();
    let finishRegistration!: (dispose: () => void) => void;
    const registration = new Promise<() => void>((resolve) => {
      finishRegistration = resolve;
    });
    listen.mockReturnValueOnce(registration);
    const api = createTauriApi(transport);
    const callback = vi.fn();
    const unsubscribe = api.onEvent(callback);
    const handler = listen.mock.calls[0]?.[1] as (event: { payload: unknown }) => void;

    handler({ payload: { id: "during-registration" } });
    expect(callback).toHaveBeenCalledWith({ id: "during-registration" });

    unsubscribe();
    handler({ payload: { id: "after-unsubscribe" } });
    expect(callback).toHaveBeenCalledOnce();

    const dispose = vi.fn();
    finishRegistration(dispose);
    await registration;
    await Promise.resolve();
    expect(dispose).toHaveBeenCalledOnce();

    unsubscribe();
    expect(dispose).toHaveBeenCalledOnce();
  });
});

describe("browser API never sends methods the web server rejects", () => {
  // Regression: the phone page logged an uncaught "Invalid request." every few
  // seconds because refreshTerminal (sent on each mobile viewport change) is
  // not in the server whitelist.
  const rpcSource = readFileSync(join(__dirname, "../../rust/crates/coterm-web/src/rpc.rs"), "utf8");
  const whitelist = new Set(
    [...(/RPC_METHODS: &\[&str\] = &\[([\s\S]*?)\];/.exec(rpcSource)?.[1] ?? "").matchAll(/"(\w+)"/g)].map((match) => match[1] ?? ""),
  );

  function rendererCalls(): Set<string> {
    const names = new Set<string>();
    const root = join(__dirname, "../../src/renderer/src");
    const walk = (directory: string): void => {
      for (const entry of readdirSync(directory)) {
        const path = join(directory, entry);
        if (statSync(path).isDirectory()) {
          if (entry !== "dev" && entry !== "api" && entry !== "i18n") walk(path);
        } else if (/\.tsx?$/.test(entry) && !entry.includes(".test.")) {
          for (const match of readFileSync(path, "utf8").matchAll(/window\.aiTerminal\??\.(\w+)/g)) names.add(match[1] ?? "");
        }
      }
    };
    walk(root);
    return names;
  }

  it("parses the server whitelist", () => {
    expect(whitelist.size).toBeGreaterThan(100);
    expect(whitelist.has("saveUpload")).toBe(true);
  });

  it("handles every non-whitelisted renderer call locally, without fetch", async () => {
    const fetch = vi.fn();
    const api = createBrowserApi({ fetch, createSocket: () => ({ close() {} }) as unknown as WebSocket });
    const leaks: string[] = [];
    for (const name of rendererCalls()) {
      if (whitelist.has(name) || name.startsWith("on") || name === "isBrowser") continue;
      const member = Reflect.get(api, name) as ((...args: unknown[]) => Promise<unknown>) | undefined;
      if (typeof member !== "function") continue;
      await member({}).catch(() => undefined);
      if (fetch.mock.calls.length > 0) leaks.push(name);
      fetch.mockClear();
    }
    expect(leaks).toEqual([]);
  });

  it("treats refreshTerminal as a local no-op and hides optional desktop hooks", async () => {
    const fetch = vi.fn();
    const api = createBrowserApi({ fetch });
    await expect(api.refreshTerminal("t1")).resolves.toBeUndefined();
    expect(Reflect.get(api, "voiceDiag")).toBeUndefined();
    expect(Reflect.get(api, "warmVoice")).toBeUndefined();
    // A truthy proxy member here made phones pick the voice test engine.
    expect(Reflect.get(api, "voiceTestHarness")).toBeUndefined();
    await expect(api.reorderTile({ terminalId: "t1", toIndex: 0 })).rejects.toThrow("桌面版");
    expect(fetch).not.toHaveBeenCalled();
  });

  it("keeps saveUpload on the server path", async () => {
    const fetch = vi.fn().mockResolvedValue(new Response(JSON.stringify({ ok: true, result: { localPath: "/u/a.jpg" } }), { status: 200 }));
    const api = createBrowserApi({ fetch });
    await expect(api.saveUpload({ name: "a.jpg", mimeType: "image/jpeg", dataBase64: "AAAA" })).resolves.toEqual({ localPath: "/u/a.jpg" });
    expect(fetch).toHaveBeenCalledTimes(1);
  });
});
