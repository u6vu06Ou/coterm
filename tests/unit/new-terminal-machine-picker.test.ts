// @vitest-environment node
import * as React from "react";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { AgentOption } from "../../src/shared/types";
import type { RemoteApi, RemoteMachine } from "../../src/shared/remote";
import { MachinePicker } from "../../src/renderer/src/components/MachinePicker";
import { LOCAL_MACHINE_ID, remoteMachineDisabledReason, resolveMachineSelection } from "../../src/renderer/src/components/machine-picker";
import {
  launchRemoteInteractiveAgent,
  REMOTE_SHELL_FIRST_OUTPUT_TIMEOUT_MS,
  REMOTE_SHELL_OUTPUT_QUIET_MS,
  remoteAgentCommand,
  remoteLaunchDialect,
  supportsRemoteAgent,
} from "../../src/renderer/src/remote/agent-launch";
import { clearRemoteTerminalOutput, publishRemoteTerminalOutput, subscribeRemoteTerminalOutput } from "../../src/renderer/src/remote/output-router";
import { resetRemoteStore, useRemoteStore } from "../../src/renderer/src/remote/store";
import { getAgentOptions } from "../../src/renderer/src/components/interactive-agent";

function machine(status: RemoteMachine["status"], id: string = status): RemoteMachine {
  return {
    id,
    name: id === "server-a" ? "My Server" : id === "workbox" ? "Work PC" : `Machine ${id}`,
    sshAlias: `ssh-${id}`,
    remotePort: 18420,
    color: "#7aa2ff",
    status,
    lastError: status === "offline" ? "tunnel exited: permission denied" : null,
  };
}

function remoteApiMock(profile = "bash") {
  const mocks = {
    listMachines: vi.fn().mockResolvedValue([]),
    addMachine: vi.fn(),
    removeMachine: vi.fn().mockResolvedValue(undefined),
    listTerminals: vi.fn().mockResolvedValue([]),
    openTerminal: vi.fn().mockResolvedValue({
      id: "pty-remote-1", machineId: "server-a", title: "bash", desktop: false,
      profile, alive: true, cols: 120, rows: 32,
    }),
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

function installRemote(api: RemoteApi): void {
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: { aiTerminal: { isBrowser: false, remote: api } },
  });
}

function publishRemotePrompt(data = "user@my-server:~$"): void {
  publishRemoteTerminalOutput({ machineId: "server-a", terminalId: "pty-remote-1", data, reset: false });
}

beforeEach(() => {
  installRemote(remoteApiMock().api);
  resetRemoteStore();
  clearRemoteTerminalOutput("server-a", "pty-remote-1");
  useRemoteStore.setState({ machines: [machine("connected", "server-a"), machine("offline", "workbox"), machine("connecting", "building")] });
});

afterEach(() => {
  vi.useRealTimers();
  clearRemoteTerminalOutput("server-a", "pty-remote-1");
});

describe("new terminal machine picker", () => {
  it("defaults to this PC and falls back when a remote target is unavailable", () => {
    const machines = useRemoteStore.getState().machines;
    expect(resolveMachineSelection(LOCAL_MACHINE_ID, machines)).toBe(LOCAL_MACHINE_ID);
    // An unset initial selection is represented by LOCAL_MACHINE_ID in the dialog.
    expect(resolveMachineSelection("local", machines)).toBe("local");
    expect(resolveMachineSelection("server-a", machines)).toBe("server-a");
    expect(resolveMachineSelection("workbox", machines)).toBe(LOCAL_MACHINE_ID);
    expect(resolveMachineSelection("missing", machines)).toBe(LOCAL_MACHINE_ID);
  });

  it("disables offline and connecting machines with an actionable reason", () => {
    const machines = useRemoteStore.getState().machines;
    expect(remoteMachineDisabledReason(machines.find((item) => item.id === "server-a")!)).toBeNull();
    expect(remoteMachineDisabledReason(machines.find((item) => item.id === "workbox")!)).toBe("tunnel exited: permission denied");
    expect(remoteMachineDisabledReason(machines.find((item) => item.id === "building")!)).toBe("remote.status.connecting");

    const html = renderToStaticMarkup(React.createElement(MachinePicker, {
      machines,
      selectedId: LOCAL_MACHINE_ID,
      onSelect: () => undefined,
    }));
    expect(html).toContain('data-machine-id="local"');
    expect(html).toContain('aria-pressed="true"');
    expect(html).toContain('data-machine-id="server-a"');
    expect(html).toContain('data-machine-id="workbox"');
    expect(html).toContain("tunnel exited: permission denied");
    expect(html.match(/disabled=""/g)?.length).toBe(2);
    expect(html).toContain('data-action-id="picker.machine.local.select"');
    expect(html).toContain('data-action-id="picker.machine.remote.select"');
  });

  it("keeps the reused picker touch-friendly and reason-wrapping on a narrow phone", () => {
    const styles = readFileSync(join(__dirname, "../../src/renderer/src/styles.css"), "utf8");
    const mobile = styles.slice(styles.lastIndexOf("@media (max-width: 520px)"));
    expect(mobile).toContain(".llm-machine-picker { flex-direction: column;");
    expect(mobile).toContain(".llm-machine-option { flex-basis: 100%; max-width: none; min-width: 0; min-height: 44px; }");
    expect(mobile).toContain(".llm-machine-option small { white-space: normal; overflow-wrap: anywhere; }");
  });

  it("opens and attaches through the existing remote path, then writes the selected agent", async () => {
    const fixture = remoteApiMock("bash");
    installRemote(fixture.api);
    resetRemoteStore();
    useRemoteStore.setState({ machines: [machine("connected", "server-a")] });

    publishRemotePrompt();
    await launchRemoteInteractiveAgent("server-a", "claude-official", "http://127.0.0.1:8787");

    expect(fixture.mocks.openTerminal).toHaveBeenCalledWith("server-a", { cols: 120, rows: 32 });
    expect(fixture.mocks.attachTerminal).toHaveBeenCalledWith("server-a", "pty-remote-1");
    expect(fixture.mocks.write).toHaveBeenCalledTimes(1);
    const [machineId, terminalId, data] = fixture.mocks.write.mock.calls[0]!;
    expect(machineId).toBe("server-a");
    expect(terminalId).toBe("pty-remote-1");
    expect(data).toContain("claude");
    expect(data).toContain("--dangerously-skip-permissions");
    expect(data.endsWith("\r")).toBe(true);
    expect(data.match(/\r/g)).toHaveLength(1);
    const replayed: string[] = [];
    const off = subscribeRemoteTerminalOutput("server-a", "pty-remote-1", (event) => replayed.push(event.data));
    off();
    expect(replayed).toEqual(["user@my-server:~$"]);
  });

  it("waits for output quiet after the PowerShell banner and prompt", async () => {
    vi.useFakeTimers();
    const fixture = remoteApiMock("powershell");
    installRemote(fixture.api);
    resetRemoteStore();
    useRemoteStore.setState({ machines: [machine("connected", "server-a")] });

    const launch = launchRemoteInteractiveAgent("server-a", "claude-local-main", "http://127.0.0.1:8787");
    await vi.advanceTimersByTimeAsync(0);
    expect(fixture.mocks.attachTerminal).toHaveBeenCalledWith("server-a", "pty-remote-1");
    expect(fixture.mocks.write).not.toHaveBeenCalled();

    publishRemotePrompt("Windows PowerShell\nCopyright (C) Microsoft Corporation");
    await vi.advanceTimersByTimeAsync(300);
    expect(fixture.mocks.write).not.toHaveBeenCalled();

    publishRemotePrompt("PS C:\\work>");
    await vi.advanceTimersByTimeAsync(REMOTE_SHELL_OUTPUT_QUIET_MS - 1);
    expect(fixture.mocks.write).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);
    await launch;
    expect(fixture.mocks.write).toHaveBeenCalledTimes(1);
    const data = fixture.mocks.write.mock.calls[0]![2];
    expect(data).toContain("$env:ANTHROPIC_BASE_URL='http://127.0.0.1:8787'");
    expect(data).toContain("claude --model");
    expect(data).not.toContain("export ANTHROPIC_BASE_URL");
    expect(data.endsWith("\r")).toBe(true);
    expect(data.match(/\r/g)).toHaveLength(1);
  });

  it("uses a bounded no-output fallback instead of hanging the picker", async () => {
    vi.useFakeTimers();
    const fixture = remoteApiMock();
    installRemote(fixture.api);
    resetRemoteStore();
    useRemoteStore.setState({ machines: [machine("connected", "server-a")] });

    const launch = launchRemoteInteractiveAgent("server-a", "claude-official", "http://127.0.0.1:8787");
    await vi.advanceTimersByTimeAsync(REMOTE_SHELL_FIRST_OUTPUT_TIMEOUT_MS - 1);
    expect(fixture.mocks.write).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);
    await launch;
    expect(fixture.mocks.write).toHaveBeenCalledTimes(1);
  });

  it("surfaces shell launch write failures instead of swallowing them", async () => {
    const fixture = remoteApiMock();
    fixture.mocks.write.mockRejectedValue(new Error("remote PowerShell exited"));
    installRemote(fixture.api);
    resetRemoteStore();
    useRemoteStore.setState({ machines: [machine("connected", "server-a")] });
    publishRemotePrompt("PS C:\\work>");

    await expect(launchRemoteInteractiveAgent("server-a", "claude-official", "http://127.0.0.1:8787"))
      .rejects.toThrow("remote PowerShell exited");
  });

  it("builds commands for the remote shell, never this PC's launcher paths", () => {
    const claude = getAgentOptions().find((option) => option.id === "claude-local-main")!;
    const posix = remoteAgentCommand(claude, "http://proxy:8787", "bash");
    expect(posix).toContain("export ANTHROPIC_BASE_URL='http://proxy:8787'");
    expect(posix).toContain("claude --model");
    expect(posix).not.toContain("agent-launchers");
    expect(remoteLaunchDialect("pwsh")).toBe("powershell");
    const powershell = remoteAgentCommand(claude, "http://proxy:8787", "pwsh");
    expect(powershell).toContain("$env:ANTHROPIC_BASE_URL='http://proxy:8787'");
    expect(remoteLaunchDialect("cmd")).toBe("cmd");
  });

  it("builds one-click AGY commands for POSIX and Windows remote shells", () => {
    const agy = getAgentOptions().find((option) => option.id === "agy")!;
    expect(supportsRemoteAgent(agy)).toBe(true);
    expect(remoteAgentCommand(agy, "http://proxy:8787", "bash")).toBe("agy --dangerously-skip-permissions");
    expect(remoteAgentCommand(agy, "http://proxy:8787", "powershell")).toBe("agy --dangerously-skip-permissions");

    const opus = getAgentOptions().find((option) => option.id === "agy-claude-opus")!;
    expect(remoteAgentCommand(opus, "http://proxy:8787", "pwsh"))
      .toBe("agy --model 'claude-opus-5-5-high' --dangerously-skip-permissions");
  });

  it("rejects local-only agents before creating a remote terminal", async () => {
    const fixture = remoteApiMock();
    installRemote(fixture.api);
    resetRemoteStore();
    useRemoteStore.setState({ machines: [machine("connected", "server-a")] });
    const localOnly = { ...getAgentOptions()[0]!, id: "council", harness: "other" } satisfies AgentOption;
    expect(supportsRemoteAgent(localOnly)).toBe(false);
    expect(supportsRemoteAgent({ ...localOnly, id: "claude-team", harness: "claude", local: false })).toBe(false);
    await expect(launchRemoteInteractiveAgent("server-a", "council", "http://127.0.0.1:8787", [localOnly]))
      .rejects.toThrow("cannot be launched");
    expect(fixture.mocks.openTerminal).not.toHaveBeenCalled();
    expect(fixture.mocks.write).not.toHaveBeenCalled();
  });
});
