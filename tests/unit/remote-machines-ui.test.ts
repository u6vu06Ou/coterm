// @vitest-environment node
import * as React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { RemoteApi, RemoteMachine, RemoteTerminalInfo } from "../../src/shared/remote";
import { createUnsupportedRemoteApi } from "../../src/shared/remote";
import { dictionaries } from "../../src/renderer/src/i18n";

const appState = { settings: { locale: "zh-TW", theme: "dark" } };
vi.mock("../../src/renderer/src/store/app-store", () => ({
  useAppStore: Object.assign(
    (selector: (state: typeof appState) => unknown) => selector(appState),
    { getState: () => appState, setState: () => undefined },
  ),
}));

// Zustand's server snapshot is the store's creation-time value. React tests
// use the current test store so SSR can render transitions too.
vi.mock("../../src/renderer/src/remote/store", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/renderer/src/remote/store")>();
  const useCurrentRemoteStore = Object.assign(
    (selector: (state: ReturnType<typeof actual.useRemoteStore.getState>) => unknown) => selector(actual.useRemoteStore.getState()),
    actual.useRemoteStore,
  );
  return { ...actual, useRemoteStore: useCurrentRemoteStore };
});

import {
  AddMachineDialog,
  RemoteDesktopSessionRow,
  RemoteDesktopSessionsDialog,
  RemoteMachinesSection,
  RemoveMachineDialog,
} from "../../src/renderer/src/remote/RemoteMachinesSection";
import { RemoteHostDialog } from "../../src/renderer/src/remote/RemoteHostDialog";
import {
  EMPTY_REMOTE_MACHINE_DRAFT,
  formatRemotePairingCode,
  remoteMachineInput,
  validateRemoteMachineDraft,
} from "../../src/renderer/src/remote/machine-input";
import {
  addRemoteMachine,
  openRemoteTerminal,
  removeRemoteMachine,
  resetRemoteStore,
  startRemoteRuntime,
  useRemoteStore,
} from "../../src/renderer/src/remote/store";

function machine(status: RemoteMachine["status"], id: string = status): RemoteMachine {
  return {
    id,
    name: `Machine ${id}`,
    sshAlias: `ssh-${id}`,
    remotePort: 18420,
    color: "#7aa2ff",
    status,
    lastError: status === "offline" ? "tunnel exited: permission denied" : null,
  };
}

function remoteApiMock() {
  const mocks = {
    listMachines: vi.fn().mockResolvedValue([]),
    addMachine: vi.fn(),
    removeMachine: vi.fn().mockResolvedValue(undefined),
    listTerminals: vi.fn().mockResolvedValue([]),
    openTerminal: vi.fn(),
    attachTerminal: vi.fn().mockResolvedValue(undefined),
    detachTerminal: vi.fn().mockResolvedValue(undefined),
    write: vi.fn().mockResolvedValue(undefined),
    resize: vi.fn().mockResolvedValue(undefined),
    closeTerminal: vi.fn().mockResolvedValue(undefined),
    hostStatus: vi.fn().mockResolvedValue({ enabled: false, running: false, sshAlias: null, reversePort: null, daemonId: null, reverseTunnel: null, lastError: null }),
    startHost: vi.fn(),
    stopHost: vi.fn(),
    pairHost: vi.fn(),
    onMachineStatus: vi.fn(() => () => undefined),
    onTerminalOutput: vi.fn(() => () => undefined),
    onTerminalState: vi.fn(() => () => undefined),
    onTerminalOpened: vi.fn(() => () => undefined),
  };
  return { api: mocks satisfies RemoteApi, mocks };
}

function installRemote(api: RemoteApi, isBrowser = false): void {
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: { aiTerminal: { isBrowser, remote: api } },
  });
}

beforeEach(() => {
  installRemote(remoteApiMock().api);
  resetRemoteStore();
  useRemoteStore.setState({ machines: [], tabs: [], selectedKey: null, error: null });
});

describe("remote machines sidebar", () => {
  it("renders connected, pulsing connecting, and offline lastError states with machine colour", () => {
    useRemoteStore.setState({
      supported: true,
      machines: [machine("connected"), machine("connecting"), machine("offline")],
    });
    const html = renderToStaticMarkup(React.createElement(RemoteMachinesSection));
    expect(html).toContain("工作機");
    expect(html).toContain("remote-machine-status connected");
    expect(html).toContain("remote-machine-status connecting");
    expect(html).toContain("remote-machine-status offline");
    expect(html).toContain("tunnel exited: permission denied");
    expect(html).toContain("#7aa2ff");
    expect(html).toContain('data-action-id="remote.machine.add.open"');
    expect(html).toContain('data-action-id="remote.host.open"');
  });

  it("shows phone machine status and opening while hiding every desktop administration control", () => {
    installRemote(remoteApiMock().api, true);
    resetRemoteStore();
    useRemoteStore.setState({
      supported: true,
      machines: [machine("connected", "server-a"), machine("offline", "workbox")],
    });
    const html = renderToStaticMarkup(React.createElement(RemoteMachinesSection));
    expect(html).toContain("工作機");
    expect(html).toContain('data-action-id="remote.machine.terminal.open"');
    expect(html).toContain("tunnel exited: permission denied");
    expect(html).not.toContain('data-action-id="remote.machine.add.open"');
    expect(html).not.toContain('data-action-id="remote.machine.remove.open"');
    expect(html).not.toContain('data-action-id="remote.machine.desktop.open"');
    expect(html).not.toContain('data-action-id="remote.host.open"');
    // Only the offline machine's new-terminal button is disabled at rest.
    expect(html.match(/disabled=""/g)?.length).toBe(1);
  });

  it("hides without throwing when a dev bridge exposes only the unsupported API", () => {
    installRemote(createUnsupportedRemoteApi());
    resetRemoteStore();
    expect(() => startRemoteRuntime()).not.toThrow();
    expect(renderToStaticMarkup(React.createElement(RemoteMachinesSection))).toBe("");
  });

  it("exposes desktop discovery/refresh actions and renders escaped session metadata", () => {
    const server = machine("connected", "workbox");
    useRemoteStore.setState({ supported: true, machines: [server] });
    const section = renderToStaticMarkup(React.createElement(RemoteMachinesSection));
    expect(section).toContain('data-action-id="remote.machine.desktop.open"');

    const dialog = renderToStaticMarkup(React.createElement(RemoteDesktopSessionsDialog, {
      machine: server, onClose: () => undefined,
    }));
    expect(dialog).toContain('data-action-id="remote.desktop.refresh"');
    expect(dialog).toContain('data-action-id="remote.desktop.close"');

    const info: RemoteTerminalInfo = {
      id: "desktop-1",
      machineId: server.id,
      title: "Worker <script>alert('x')</script>",
      desktop: true,
      profile: "claude",
      alive: true,
      cols: 120,
      rows: 35,
      cwd: "C:\\work\\coterm",
      ptyState: "waiting",
    };
    const row = renderToStaticMarkup(React.createElement(RemoteDesktopSessionRow, {
      info, attaching: false, disabled: false, onAttach: () => undefined,
    }));
    expect(row).toContain('data-terminal-id="desktop-1"');
    expect(row).toContain('data-action-id="remote.desktop.terminal.attach"');
    expect(row).toContain("claude");
    expect(row).toContain("waiting");
    expect(row).toContain("C:\\work\\coterm");
    expect(row).toContain("Worker &lt;script&gt;alert(&#x27;x&#x27;)&lt;/script&gt;");
    expect(row).not.toContain("<script>alert");
  });

  it("renders the add and host forms with empty initial inputs and generic placeholders", () => {
    const addHtml = renderToStaticMarkup(React.createElement(AddMachineDialog, { onClose: () => undefined }));
    expect(addHtml).toContain("~/.ssh/config");
    expect(addHtml).toContain('placeholder="my-server"');
    expect(addHtml).toContain('placeholder="18420"');
    expect(addHtml).not.toContain('value="18420"');
    expect(addHtml).toContain('maxLength="8"');

    const hostHtml = renderToStaticMarkup(React.createElement(RemoteHostDialog, { onClose: () => undefined }));
    expect(hostHtml).toContain('data-action-id="remote.host.alias"');
    expect(hostHtml).toContain('placeholder="my-server"');
    expect(hostHtml).toContain('placeholder="18421"');
    expect(hostHtml).not.toContain('value="vm"');
    expect(hostHtml).not.toContain('value="18421"');
  });
});

describe("add machine dialog validation and API flows", () => {
  const valid = { ...EMPTY_REMOTE_MACHINE_DRAFT, name: "My Server", sshAlias: "my-server", code: "ABCD2345" };

  it("requires alias and rejects wrong code length and the ambiguous alphabet", () => {
    expect(validateRemoteMachineDraft({ ...valid, sshAlias: " " })).toBe("remote.add.error.alias");
    expect(validateRemoteMachineDraft({ ...valid, code: "ABC2345" })).toBe("remote.add.error.codeLength");
    for (const ambiguous of ["0", "O", "1", "I"]) {
      expect(validateRemoteMachineDraft({ ...valid, code: `ABC${ambiguous}2345` })).toBe("remote.add.error.codeAlphabet");
    }
    expect(validateRemoteMachineDraft(valid)).toBeNull();
  });

  it("uppercases and formats the code while preserving ambiguous characters for validation", () => {
    expect(formatRemotePairingCode("ab-cd 2345")).toBe("ABCD2345");
    expect(formatRemotePairingCode("abo12345")).toBe("ABO12345");
    expect(remoteMachineInput(valid)).toEqual({ name: "My Server", sshAlias: "my-server", remotePort: 18420, code: "ABCD2345" });
  });

  it("adds a machine on success", async () => {
    const fixture = remoteApiMock();
    const api = fixture.api;
    const added = machine("connected", "server-1");
    vi.mocked(fixture.mocks.addMachine).mockResolvedValue(added);
    installRemote(api);
    resetRemoteStore();
    await expect(addRemoteMachine(remoteMachineInput(valid))).resolves.toEqual(added);
    expect(fixture.mocks.addMachine).toHaveBeenCalledWith({ name: "My Server", sshAlias: "my-server", remotePort: 18420, code: "ABCD2345" });
    expect(useRemoteStore.getState().machines).toEqual([added]);
  });

  it("surfaces an add rejection and does not insert a partial machine", async () => {
    const fixture = remoteApiMock();
    const api = fixture.api;
    vi.mocked(fixture.mocks.addMachine).mockRejectedValue(new Error("pairing code expired"));
    installRemote(api);
    resetRemoteStore();
    await expect(addRemoteMachine(remoteMachineInput(valid))).rejects.toThrow("pairing code expired");
    expect(useRemoteStore.getState().machines).toEqual([]);
  });
});

describe("machine terminal and removal actions", () => {
  it("opens with the pane grid then attaches; per-machine + uses this action", async () => {
    const fixture = remoteApiMock();
    const api = fixture.api;
    const vm = machine("connected", "vm-1");
    vi.mocked(fixture.mocks.openTerminal).mockResolvedValue({ id: "pty-1", machineId: vm.id, title: "bash", desktop: false, alive: true, cols: 110, rows: 29 });
    installRemote(api);
    resetRemoteStore();
    useRemoteStore.setState({ machines: [vm] });
    await openRemoteTerminal(vm.id, { cols: 110, rows: 29 });
    expect(fixture.mocks.openTerminal).toHaveBeenCalledWith(vm.id, { cols: 110, rows: 29 });
    expect(fixture.mocks.attachTerminal).toHaveBeenCalledWith(vm.id, "pty-1");
    expect(vi.mocked(fixture.mocks.openTerminal).mock.invocationCallOrder[0]).toBeLessThan(vi.mocked(fixture.mocks.attachTerminal).mock.invocationCallOrder[0]!);
    expect(useRemoteStore.getState().selectedKey).toBe("remote:vm-1:pty-1");
    const html = renderToStaticMarkup(React.createElement(RemoteMachinesSection));
    expect(html).toContain('data-action-id="remote.machine.terminal.open"');
  });

  it("shows revoke confirmation and removes only after removeMachine resolves", async () => {
    const fixture = remoteApiMock();
    const api = fixture.api;
    const vm = machine("connected", "vm-1");
    installRemote(api);
    resetRemoteStore();
    useRemoteStore.setState({ machines: [vm] });
    const html = renderToStaticMarkup(React.createElement(RemoveMachineDialog, { machine: vm, onClose: () => undefined }));
    expect(html).toContain("撤銷");
    expect(html).toContain("配對");
    await removeRemoteMachine(vm.id);
    expect(fixture.mocks.removeMachine).toHaveBeenCalledWith(vm.id);
    expect(useRemoteStore.getState().machines).toEqual([]);
  });
});

describe("remote i18n", () => {
  it("defines all renderer keys in both locales with the required link-down copy", () => {
    const keys = Object.keys(dictionaries["zh-TW"]).filter((key) => key.startsWith("remote."));
    expect(keys.length).toBeGreaterThan(30);
    for (const key of keys) {
      expect(dictionaries["en-US"], key).toHaveProperty(key);
    }
    expect(dictionaries["zh-TW"]["remote.terminal.detached"]).toBe("與 {name} 的連線中斷，正在重新連線…");
    expect(dictionaries["zh-TW"]["remote.terminal.lost"]).toBe("遠端終端機已不存在");
  });
});
