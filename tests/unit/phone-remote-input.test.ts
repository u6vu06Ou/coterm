// @vitest-environment node
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { RemoteApi, RemoteMachine } from "../../src/shared/remote";
import type { TerminalWriteInput } from "../../src/shared/types";
import { mobileInputController } from "../../src/renderer/src/components/mobile/mobile-input-controller";
import { resolveActiveInputTerminalId } from "../../src/renderer/src/components/topbar-logic";
import { resetRemoteStore, useRemoteStore, remoteTabKey } from "../../src/renderer/src/remote/store";
import { writeTerminalPaneInput } from "../../src/renderer/src/terminal-input";

const server: RemoteMachine = {
  id: "server-a",
  name: "My Server",
  sshAlias: "my-server",
  remotePort: 18420,
  color: "#7aa2ff",
  status: "connected",
  lastError: null,
};

function install() {
  const remote = {
    listMachines: vi.fn().mockResolvedValue([server]),
    addMachine: vi.fn(),
    removeMachine: vi.fn(),
    listTerminals: vi.fn().mockResolvedValue([]),
    openTerminal: vi.fn(),
    attachTerminal: vi.fn(),
    detachTerminal: vi.fn(),
    write: vi.fn().mockResolvedValue(undefined),
    resize: vi.fn(),
    closeTerminal: vi.fn(),
    hostStatus: vi.fn(),
    startHost: vi.fn(),
    stopHost: vi.fn(),
    pairHost: vi.fn(),
    onMachineStatus: vi.fn(() => () => undefined),
    onTerminalOutput: vi.fn(() => () => undefined),
    onTerminalState: vi.fn(() => () => undefined),
    onTerminalOpened: vi.fn(() => () => undefined),
  } satisfies RemoteApi;
  const writeTerminal = vi.fn<(input: TerminalWriteInput) => Promise<void>>().mockResolvedValue(undefined);
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: { aiTerminal: { isBrowser: true, remote, writeTerminal } },
  });
  resetRemoteStore();
  useRemoteStore.setState({
    machines: [server],
    tabs: [{
      key: remoteTabKey(server.id, "pty-1"),
      machineId: server.id,
      terminalId: "pty-1",
      title: "bash",
      machineName: server.name,
      color: server.color,
      desktop: false,
      profile: "bash",
      cols: 100,
      rows: 30,
      state: "attached",
      exitCode: null,
      startedAt: new Date(0).toISOString(),
    }],
  });
  mobileInputController.resetForTest();
  return { remote, writeTerminal };
}

describe("phone remote terminal input", () => {
  beforeEach(() => {
    install();
  });

  it("uses the selected remote pane for mobile Enter instead of treating it as no terminal", () => {
    const key = remoteTabKey(server.id, "pty-1");
    expect(resolveActiveInputTerminalId(key, "local-1")).toBe(key);
    expect(resolveActiveInputTerminalId(null, "local-1")).toBe("local-1");
    expect(resolveActiveInputTerminalId(null, null)).toBeNull();
  });

  it("submits the phone composer and toolbar Enter through remote.write, not local writeTerminal", async () => {
    const { remote, writeTerminal } = install();
    const key = remoteTabKey(server.id, "pty-1");
    mobileInputController.open({ terminalId: key, reason: "toolbar" });
    mobileInputController.setDraft(key, "echo hi");

    await expect(mobileInputController.submit(writeTerminalPaneInput)).resolves.toBe(true);
    expect(remote.write).toHaveBeenCalledExactlyOnceWith(server.id, "pty-1", "\x1b[200~echo hi\x1b[201~");

    await writeTerminalPaneInput({ terminalId: key, data: "\r", source: "mobile-composer" });
    expect(remote.write).toHaveBeenLastCalledWith(server.id, "pty-1", "\r");
    expect(writeTerminal).not.toHaveBeenCalled();
  });

  it("does not misdirect a detached remote draft into the selected local PTY", async () => {
    const { remote, writeTerminal } = install();
    const key = remoteTabKey(server.id, "pty-1");
    useRemoteStore.setState((state) => ({
      tabs: state.tabs.map((tab) => tab.key === key ? { ...tab, state: "detached" } : tab),
    }));
    mobileInputController.open({ terminalId: key, reason: "toolbar" });
    mobileInputController.setDraft(key, "must not leak locally");

    await expect(mobileInputController.submit(writeTerminalPaneInput)).resolves.toBe(false);
    expect(remote.write).not.toHaveBeenCalled();
    expect(writeTerminal).not.toHaveBeenCalled();
    expect(mobileInputController.getSnapshot().error).toContain("disconnected");
  });

  it("keeps local composer writes on the existing local API", async () => {
    const { remote, writeTerminal } = install();
    await writeTerminalPaneInput({ terminalId: "local-1", data: "echo local", source: "mobile-composer" });
    expect(writeTerminal).toHaveBeenCalledExactlyOnceWith({ terminalId: "local-1", data: "echo local", source: "mobile-composer" });
    expect(remote.write).not.toHaveBeenCalled();
  });
});
