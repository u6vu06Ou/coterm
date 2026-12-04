import { describe, expect, it, vi } from "vitest";
import { createBrowserApi } from "../../src/renderer/src/api/browser-api";
import {
  createTauriApi,
  type TauriAdapterTransport,
} from "../../src/renderer/src/api/tauri-api";
import {
  REMOTE_NOT_SUPPORTED,
  RemoteNotSupportedError,
} from "../../src/shared/remote";

describe("Tauri remote API", () => {
  it("uses the exact remote commands and argument envelopes", async () => {
    const invoke = vi.fn().mockResolvedValue(undefined);
    const transport = {
      invoke,
      listen: vi.fn().mockResolvedValue(vi.fn()),
    } as unknown as TauriAdapterTransport;
    const api = createTauriApi(transport);
    const addInput = {
      name: "Build VM",
      sshAlias: "build-vm",
      remotePort: 18420,
      code: "ABCD2345",
    };

    await api.remote.listMachines();
    await api.remote.addMachine(addInput);
    await api.remote.removeMachine("machine-1");
    await api.remote.listTerminals("machine-1");
    await api.remote.openTerminal("machine-1", { cols: 120, rows: 32 });
    await api.remote.attachTerminal("machine-1", "terminal-1");
    await api.remote.detachTerminal("machine-1", "terminal-1");
    await api.remote.write("machine-1", "terminal-1", "printf 'hello'\r");
    await api.remote.resize("machine-1", "terminal-1", 100, 40);
    await api.remote.closeTerminal("machine-1", "terminal-1");
    await api.remote.hostStatus();
    await api.remote.startHost({ sshAlias: "my-server", reversePort: 18421 });
    await api.remote.stopHost();
    await api.remote.pairHost();

    expect(invoke.mock.calls).toEqual([
      ["remote:machines:list", undefined],
      ["remote:machine:add", { input: addInput }],
      ["remote:machine:remove", { machineId: "machine-1" }],
      ["remote:terminals:list", { machineId: "machine-1" }],
      ["remote:terminal:open", { input: { machineId: "machine-1", cols: 120, rows: 32 } }],
      ["remote:terminal:attach", { input: { machineId: "machine-1", terminalId: "terminal-1" } }],
      ["remote:terminal:detach", { input: { machineId: "machine-1", terminalId: "terminal-1" } }],
      ["remote:terminal:write",{
        input: { machineId: "machine-1", terminalId: "terminal-1", data: "printf 'hello'\r" },
      }],
      ["remote:terminal:resize", {
        input: { machineId: "machine-1", terminalId: "terminal-1", cols: 100, rows: 40 },
      }],
      ["remote:terminal:close", { input: { machineId: "machine-1", terminalId: "terminal-1" } }],
      ["remote:host:status", undefined],
      ["remote:host:start", { input: { sshAlias: "my-server", reversePort: 18421 } }],
      ["remote:host:stop", undefined],
      ["remote:host:pair", undefined],
    ]);
  });

  it("delivers machine status, terminal output, and terminal state events", async () => {
    const handlers = new Map<string, (event: { payload: unknown }) => void>();
    const disposers: Array<ReturnType<typeof vi.fn>> = [];
    const listen = vi.fn(async (
      channel: string,
      handler: (event: { payload: unknown }) => void,
    ) => {
      handlers.set(channel, handler);
      const dispose = vi.fn();
      disposers.push(dispose);
      return dispose;
    });
    const transport = {
      invoke: vi.fn(),
      listen,
    } as unknown as TauriAdapterTransport;
    const api = createTauriApi(transport);
    const onMachineStatus = vi.fn();
    const onTerminalOutput = vi.fn();
    const onTerminalState = vi.fn();
    const onTerminalOpened = vi.fn();

    const unsubscribes = [
      api.remote.onMachineStatus(onMachineStatus),
      api.remote.onTerminalOutput(onTerminalOutput),
      api.remote.onTerminalState(onTerminalState),
      api.remote.onTerminalOpened(onTerminalOpened),
    ];

    expect(listen.mock.calls.map(([channel]) => channel)).toEqual([
      "remote:machine-status",
      "remote:terminal-output",
      "remote:terminal-state",
      "remote:terminal-opened",
    ]);

    const machine = {
      id: "machine-1",
      name: "Build VM",
      sshAlias: "build-vm",
      remotePort: 18420,
      color: "#67dfbe",
      status: "connected",
      lastError: null,
    };
    const output = {
      machineId: "machine-1",
      terminalId: "terminal-1",
      data: "snapshot",
      reset: true,
    };
    const state = {
      machineId: "machine-1",
      terminalId: "terminal-1",
      state: "exited",
      exitCode: 0,
      message: null,
    };
    handlers.get("remote:machine-status")?.({ payload: machine });
    handlers.get("remote:terminal-output")?.({ payload: output });
    handlers.get("remote:terminal-state")?.({ payload: state });
    handlers.get("remote:terminal-opened")?.({ payload: machine });

    expect(onMachineStatus).toHaveBeenCalledWith(machine);
    expect(onTerminalOutput).toHaveBeenCalledWith(output);
    expect(onTerminalState).toHaveBeenCalledWith(state);
    expect(onTerminalOpened).toHaveBeenCalledWith(machine);

    await Promise.resolve();
    for (const unsubscribe of unsubscribes) unsubscribe();
    for (const dispose of disposers) expect(dispose).toHaveBeenCalledOnce();
  });
});

describe("browser remote API", () => {
  it("sends only pane operations over RPC and locally rejects all administration", async () => {
    const fetch = vi.fn().mockImplementation(async () => new Response(
      JSON.stringify({ ok: true, result: null }),
      { status: 200 },
    ));
    const api = createBrowserApi({ fetch });
    const paneOperations: Array<() => Promise<unknown>> = [
      () => api.remote.listMachines(),
      () => api.remote.listTerminals("machine-1"),
      () => api.remote.openTerminal("machine-1", { cols: 120, rows: 32 }),
      () => api.remote.attachTerminal("machine-1", "terminal-1"),
      () => api.remote.detachTerminal("machine-1", "terminal-1"),
      () => api.remote.write("machine-1", "terminal-1", "input"),
      () => api.remote.resize("machine-1", "terminal-1", 100, 40),
      () => api.remote.closeTerminal("machine-1", "terminal-1"),
    ];
    for (const operation of paneOperations) await expect(operation()).resolves.toBeNull();
    expect(fetch.mock.calls.map(([, init]) => JSON.parse(String(init?.body)).method)).toEqual([
      "remoteListMachines", "remoteListTerminals", "remoteOpenTerminal", "remoteAttachTerminal",
      "remoteDetachTerminal", "remoteWriteTerminal", "remoteResizeTerminal", "remoteCloseTerminal",
    ]);

    fetch.mockClear();
    const adminOperations: Array<() => Promise<unknown>> = [
      () => api.remote.addMachine({ name: "My Server", sshAlias: "my-server", code: "ABCD2345" }),
      () => api.remote.removeMachine("machine-1"),
      () => api.remote.hostStatus(),
      () => api.remote.startHost({ sshAlias: "my-server", reversePort: 18421 }),
      () => api.remote.stopHost(),
      () => api.remote.pairHost(),
    ];
    for (const operation of adminOperations) {
      await expect(operation()).rejects.toBeInstanceOf(RemoteNotSupportedError);
      await expect(operation()).rejects.toMatchObject({ code: REMOTE_NOT_SUPPORTED });
    }
    expect(fetch).not.toHaveBeenCalled();
  });

  it("subscribes to live machine and pane events without issuing an RPC", () => {
    const fetch = vi.fn();
    const socket = {
      onmessage: null as ((event: MessageEvent) => void) | null,
      onclose: null as (() => void) | null,
      close: vi.fn(),
    };
    const api = createBrowserApi({
      fetch,
      createSocket: () => socket as unknown as WebSocket,
    });
    const subscriptions = [
      () => api.remote.onMachineStatus(vi.fn()),
      () => api.remote.onTerminalOutput(vi.fn()),
      () => api.remote.onTerminalState(vi.fn()),
      () => api.remote.onTerminalOpened(vi.fn()),
    ];

    for (const subscribe of subscriptions) expect(subscribe()).toBeTypeOf("function");
    expect(fetch).not.toHaveBeenCalled();
  });
});
