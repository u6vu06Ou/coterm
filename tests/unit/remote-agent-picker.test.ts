// @vitest-environment node
import * as React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { RemoteApi, RemoteMachine } from "../../src/shared/remote";

vi.mock("../../src/renderer/src/store/app-store", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/renderer/src/store/app-store")>();
  const useCurrentAppStore = Object.assign(
    (selector: (state: ReturnType<typeof actual.useAppStore.getState>) => unknown) => selector(actual.useAppStore.getState()),
    actual.useAppStore,
  );
  return { ...actual, useAppStore: useCurrentAppStore };
});

vi.mock("../../src/renderer/src/remote/store", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/renderer/src/remote/store")>();
  const useCurrentRemoteStore = Object.assign(
    (selector: (state: ReturnType<typeof actual.useRemoteStore.getState>) => unknown) => selector(actual.useRemoteStore.getState()),
    actual.useRemoteStore,
  );
  return { ...actual, useRemoteStore: useCurrentRemoteStore };
});

import { LLMPickerDialog } from "../../src/renderer/src/components/LLMPickerDialog";
import { getAgentOptions } from "../../src/renderer/src/components/interactive-agent";
import { RemoteMachinesSection } from "../../src/renderer/src/remote/RemoteMachinesSection";
import { resetRemoteStore, useRemoteStore } from "../../src/renderer/src/remote/store";
import { useAppStore } from "../../src/renderer/src/store/app-store";

const server: RemoteMachine = {
  id: "server-a",
  name: "My Server",
  sshAlias: "my-server",
  remotePort: 18420,
  color: "#7aa2ff",
  status: "connected",
  lastError: null,
};

function installRemote(): void {
  const remote = {
    listMachines: vi.fn().mockResolvedValue([server]),
    addMachine: vi.fn(),
    removeMachine: vi.fn(),
    listTerminals: vi.fn().mockResolvedValue([]),
    openTerminal: vi.fn(),
    attachTerminal: vi.fn(),
    detachTerminal: vi.fn(),
    write: vi.fn(),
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
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: { aiTerminal: { isBrowser: true, remote } },
  });
}

beforeEach(() => {
  installRemote();
  resetRemoteStore();
  useRemoteStore.setState({ machines: [server] });
  useAppStore.setState({ pickerState: null });
});

describe("per-machine agent picker", () => {
  it("offers the same plain/agent choices as local project +, fixed to the chosen machine", () => {
    useAppStore.setState({ pickerState: { paneId: "", machineId: server.id } });
    const html = renderToStaticMarkup(React.createElement(LLMPickerDialog));

    expect(html).toContain('data-action-id="picker.plain.select"');
    for (const option of getAgentOptions().filter((candidate) => !candidate.hidden)) {
      expect(html).toContain(`data-agent-id="${option.id}"`);
    }
    // This is the chosen machine's +, not another local/remote machine picker.
    // In particular there is no local fallback if the remote open fails.
    expect(html).not.toContain('data-action-id="picker.machine.local.select"');
    expect(html).toContain("claude-official");
    expect(html).toContain("codex-official");
    expect(html).toContain('data-agent-id="agy"');
  });

  it("keeps the per-machine + entry point in the phone-safe machine section", () => {
    const html = renderToStaticMarkup(React.createElement(RemoteMachinesSection));
    expect(html).toContain('data-action-id="remote.machine.terminal.open"');
    expect(html).toContain('data-machine-id="server-a"');
    expect(html).not.toContain('data-action-id="remote.machine.add.open"');
    expect(html).not.toContain('data-action-id="remote.host.open"');
  });
});
