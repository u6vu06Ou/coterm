// @vitest-environment node
import * as React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { RemoteApi, RemoteMachine, RemoteTerminalInfo } from "../../src/shared/remote";
import { TerminalHydrationCoordinator } from "../../src/renderer/src/components/terminal-hydration";

const appState = { settings: { locale: "zh-TW", theme: "dark" } };
vi.mock("../../src/renderer/src/store/app-store", () => ({
  useAppStore: Object.assign(
    (selector: (state: typeof appState) => unknown) => selector(appState),
    { getState: () => appState, setState: () => undefined },
  ),
}));

vi.mock("../../src/renderer/src/remote/store", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/renderer/src/remote/store")>();
  const useCurrentRemoteStore = Object.assign(
    (selector: (state: ReturnType<typeof actual.useRemoteStore.getState>) => unknown) => selector(actual.useRemoteStore.getState()),
    actual.useRemoteStore,
  );
  return { ...actual, useRemoteStore: useCurrentRemoteStore };
});

import {
  canWriteRemoteTerminal,
  remoteOutputForXterm,
  sendRemoteTerminalInput,
} from "../../src/renderer/src/remote/model";
import { RemoteTerminalStatusBanner } from "../../src/renderer/src/remote/RemoteTerminalStatusBanner";
import { publishRemoteTerminalOutput, subscribeRemoteTerminalOutput } from "../../src/renderer/src/remote/output-router";
import { RemoteTabStrip } from "../../src/renderer/src/remote/RemoteTabStrip";
import { infoForRemoteTab } from "../../src/renderer/src/remote/terminal-info";
import {
  applyRemoteMachineStatus,
  applyRemoteTerminalOpened,
  applyRemoteTerminalState,
  attachRemoteDesktopTerminal,
  closeRemoteTerminal,
  openRemoteTerminal,
  replaceLostRemoteTerminal,
  resetRemoteStore,
  useRemoteStore,
} from "../../src/renderer/src/remote/store";
const vm: RemoteMachine = {
  id: "server-1",
  name: "My Server",
  sshAlias: "my-server",
  remotePort: 18420,
  color: "#b48eff",
  status: "connected",
  lastError: null,
};

function desktopInfo(patch: Partial<RemoteTerminalInfo> = {}): RemoteTerminalInfo {
  return {
    id: "desktop-1",
    machineId: vm.id,
    title: "Claude · <worker>",
    desktop: true,
    profile: "claude",
    alive: true,
    cols: 132,
    rows: 41,
    cwd: "C:\\work\\coterm",
    ptyState: "running",
    ...patch,
  };
}

function apiMock() {
  const mocks = {
    listMachines: vi.fn().mockResolvedValue([vm]),
    addMachine: vi.fn(),
    removeMachine: vi.fn().mockResolvedValue(undefined),
    listTerminals: vi.fn().mockResolvedValue([]),
    openTerminal: vi.fn().mockResolvedValue({ id: "pty-1", machineId: vm.id, title: "bash", desktop: false, alive: true, cols: 100, rows: 30 }),
    attachTerminal: vi.fn().mockResolvedValue(undefined),
    detachTerminal: vi.fn().mockResolvedValue(undefined),
    write: vi.fn().mockResolvedValue(undefined),
    resize: vi.fn().mockResolvedValue(undefined),
    closeTerminal: vi.fn().mockResolvedValue(undefined),
    hostStatus: vi.fn(),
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

function install(api: RemoteApi): void {
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: { aiTerminal: { isBrowser: false, remote: api } },
  });
  resetRemoteStore();
  useRemoteStore.setState({ machines: [vm] });
}

beforeEach(() => {
  install(apiMock().api);
});

describe("remote xterm output", () => {
  it("turns reset output into an authoritative screen replacement", () => {
    const mapped = remoteOutputForXterm({ data: "fresh snapshot", reset: true }, 7);
    expect(mapped).toEqual({ data: "fresh snapshot", replace: true, force: true, revision: 7 });
    const coordinator = new TerminalHydrationCoordinator();
    expect(coordinator.acceptSnapshot({ ready: true, ...mapped })).toEqual({
      kind: "replace",
      snapshot: "fresh snapshot",
      trailing: "",
      revision: 7,
    });
  });

  it("keeps ordinary output on the append path", () => {
    expect(remoteOutputForXterm({ data: "hello", reset: false }, 8)).toEqual({ data: "hello", revision: 8 });
  });

  it("hands an attach snapshot to xterm even when it arrived before pane mount", () => {
    const received: Array<{ data: string; reset: boolean }> = [];
    publishRemoteTerminalOutput({ machineId: "pre-mount", terminalId: "pty", data: "snapshot", reset: true });
    publishRemoteTerminalOutput({ machineId: "pre-mount", terminalId: "pty", data: "next", reset: false });
    const unsubscribe = subscribeRemoteTerminalOutput("pre-mount", "pty", (event) => {
      received.push({ data: event.data, reset: event.reset });
    });
    expect(received).toEqual([
      { data: "snapshot", reset: true },
      { data: "next", reset: false },
    ]);
    unsubscribe();
  });
});

describe("remote terminal link state and input", () => {
  it("drops detached/lost/exited input without buffering and resumes attached writes", async () => {
    const fixture = apiMock();
    const api = fixture.api;
    expect(canWriteRemoteTerminal("detached")).toBe(false);
    await expect(sendRemoteTerminalInput(api, vm.id, "pty-1", "detached", "dropped")).resolves.toBe(false);
    await expect(sendRemoteTerminalInput(api, vm.id, "pty-1", "lost", "dropped")).resolves.toBe(false);
    await expect(sendRemoteTerminalInput(api, vm.id, "pty-1", "exited", "dropped")).resolves.toBe(false);
    expect(fixture.mocks.write).not.toHaveBeenCalled();
    await expect(sendRemoteTerminalInput(api, vm.id, "pty-1", "attached", "中文\n")).resolves.toBe(true);
    expect(fixture.mocks.write).toHaveBeenCalledExactlyOnceWith(vm.id, "pty-1", "中文\n");
  });

  it("shows the detached banner, removes it on attached, and offers a new tab on lost", () => {
    const detached = renderToStaticMarkup(React.createElement(RemoteTerminalStatusBanner, {
      state: "detached", machineName: "My Server", onOpenNew: () => undefined,
    }));
    expect(detached).toContain("與 My Server 的連線中斷，正在重新連線…");
    expect(renderToStaticMarkup(React.createElement(RemoteTerminalStatusBanner, {
      state: "attached", machineName: "My Server", onOpenNew: () => undefined,
    }))).toBe("");
    const lost = renderToStaticMarkup(React.createElement(RemoteTerminalStatusBanner, {
      state: "lost", machineName: "My Server", onOpenNew: () => undefined,
    }));
    expect(lost).toContain("遠端終端機已不存在");
    expect(lost).toContain('data-action-id="remote.terminal.lost.open"');
  });

  it("does not offer a replacement spawn for a lost desktop session", () => {
    const lost = renderToStaticMarkup(React.createElement(RemoteTerminalStatusBanner, {
      state: "lost", machineName: "My Server", isDesktop: true, onOpenNew: () => undefined,
    }));
    expect(lost).toContain("工作機桌機 session 已不存在");
    expect(lost).not.toContain('data-action-id="remote.terminal.lost.open"');
  });

  it("marks tabs detached while offline and reattaches open tabs after reconnect", async () => {
    const fixture = apiMock();
    const api = fixture.api;
    install(api);
    await openRemoteTerminal(vm.id, { cols: 100, rows: 30 });
    vi.mocked(fixture.mocks.attachTerminal).mockClear();
    applyRemoteMachineStatus({ ...vm, status: "offline", lastError: "tunnel down" });
    expect(useRemoteStore.getState().tabs[0]?.state).toBe("detached");
    applyRemoteTerminalState({ machineId: vm.id, terminalId: "pty-1", state: "detached", exitCode: null });
    applyRemoteMachineStatus({ ...vm, status: "connected" });
    expect(fixture.mocks.attachTerminal).toHaveBeenCalledExactlyOnceWith(vm.id, "pty-1");
    applyRemoteTerminalState({ machineId: vm.id, terminalId: "pty-1", state: "attached", exitCode: null });
    expect(useRemoteStore.getState().tabs[0]?.state).toBe("attached");
    applyRemoteTerminalState({ machineId: vm.id, terminalId: "pty-1", state: "lost", exitCode: null });
    expect(useRemoteStore.getState().tabs[0]?.state).toBe("lost");
  });
});

describe("remote tab model", () => {
  it("mirrors one phone-opened terminal onto desktop without selecting or duplicating it", () => {
    const fixture = apiMock();
    install(fixture.api);
    const info: RemoteTerminalInfo = {
      id: "phone-pty-1", machineId: vm.id, title: "phone shell", desktop: false,
      profile: "bash", alive: true, cols: 80, rows: 24, cwd: "/home/work", ptyState: "running",
    };

    applyRemoteTerminalOpened(info);
    applyRemoteTerminalOpened(info);

    expect(useRemoteStore.getState().tabs).toHaveLength(1);
    expect(useRemoteStore.getState().tabs[0]).toMatchObject({ terminalId: info.id, title: info.title });
    expect(useRemoteStore.getState().selectedKey).toBeNull();
    expect(fixture.mocks.openTerminal).not.toHaveBeenCalled();
    expect(fixture.mocks.attachTerminal).toHaveBeenCalledExactlyOnceWith(vm.id, info.id);
  });

  it("shows machine badge/title and closeTerminal removes the tab", async () => {
    const fixture = apiMock();
    const api = fixture.api;
    install(api);
    const tab = await openRemoteTerminal(vm.id, { cols: 100, rows: 30 });
    const html = renderToStaticMarkup(React.createElement(RemoteTabStrip, { summaries: {} }));
    expect(html).toContain("My Server · bash");
    expect(html).toContain("remote-tab-machine");
    expect(html).toContain("#b48eff");
    expect(html).toContain('data-action-id="remote.terminal.select"');
    expect(html).not.toContain("remote-terminal-tab-close");
    expect(html).not.toContain('data-action-id="remote.terminal.tab.close"');
    await closeRemoteTerminal(tab.key);
    expect(fixture.mocks.closeTerminal).toHaveBeenCalledExactlyOnceWith(vm.id, "pty-1");
    expect(fixture.mocks.detachTerminal).not.toHaveBeenCalled();
    expect(useRemoteStore.getState().tabs).toEqual([]);
    expect(useRemoteStore.getState().selectedKey).toBeNull();
  });

  it("attaches a listed desktop session without refreshing or spawning a PTY", async () => {
    const fixture = apiMock();
    install(fixture.api);
    const info = desktopInfo();
    const tab = await attachRemoteDesktopTerminal(vm.id, info.id, info);

    expect(fixture.mocks.listTerminals).not.toHaveBeenCalled();
    expect(fixture.mocks.openTerminal).not.toHaveBeenCalled();
    expect(fixture.mocks.attachTerminal).toHaveBeenCalledExactlyOnceWith(vm.id, info.id);
    expect(tab).toMatchObject({
      key: `remote:${vm.id}:${info.id}`,
      desktop: true,
      cols: 132,
      rows: 41,
      state: "attached",
    });
    const html = renderToStaticMarkup(React.createElement(RemoteTabStrip, { summaries: {} }));
    expect(html).toContain("桌機 session");
    expect(html).toContain("Claude · &lt;worker&gt;");
  });

  it("fetches an unlisted desktop session and refuses to relabel daemon terminals", async () => {
    const fixture = apiMock();
    install(fixture.api);
    vi.mocked(fixture.mocks.listTerminals).mockResolvedValue([
      desktopInfo({ id: "daemon-1", desktop: false }),
      desktopInfo(),
    ]);
    await expect(attachRemoteDesktopTerminal(vm.id, "daemon-1")).rejects.toThrow("Remote desktop terminal is unavailable.");
    expect(fixture.mocks.attachTerminal).not.toHaveBeenCalled();

    const tab = await attachRemoteDesktopTerminal(vm.id, "desktop-1");
    expect(fixture.mocks.listTerminals).toHaveBeenCalledTimes(2);
    expect(fixture.mocks.openTerminal).not.toHaveBeenCalled();
    expect(fixture.mocks.attachTerminal).toHaveBeenCalledExactlyOnceWith(vm.id, "desktop-1");
    expect(tab.desktop).toBe(true);
  });

  it("detaches and discards a desktop tab without killing its PTY, even if detach fails", async () => {
    const fixture = apiMock();
    install(fixture.api);
    const info = desktopInfo();
    await attachRemoteDesktopTerminal(vm.id, info.id, info);
    await replaceLostRemoteTerminal(`remote:${vm.id}:${info.id}`, { cols: 90, rows: 20 });
    expect(fixture.mocks.openTerminal).not.toHaveBeenCalled();
    expect(useRemoteStore.getState().tabs).toHaveLength(1);

    vi.mocked(fixture.mocks.detachTerminal).mockRejectedValueOnce(new Error("link down"));
    await closeRemoteTerminal(`remote:${vm.id}:${info.id}`);
    expect(fixture.mocks.detachTerminal).toHaveBeenCalledExactlyOnceWith(vm.id, info.id);
    expect(fixture.mocks.closeTerminal).not.toHaveBeenCalled();
    expect(useRemoteStore.getState().tabs).toEqual([]);
    expect(useRemoteStore.getState().selectedKey).toBeNull();
  });
});

describe("remote terminal header metadata", () => {
  it("uses the daemon-reported shell profile instead of assuming bash", async () => {
    const fixture = apiMock();
    vi.mocked(fixture.mocks.openTerminal).mockResolvedValue({
      id: "windows-1",
      machineId: vm.id,
      title: "PowerShell",
      desktop: true,
      profile: "powershell",
      alive: true,
      cols: 100,
      rows: 30,
    });
    install(fixture.api);
    const tab = await openRemoteTerminal(vm.id, { cols: 100, rows: 30 });
    expect(infoForRemoteTab(tab).profile).toBe("powershell");
    const { profile: _profile, ...withoutProfile } = tab;
    expect(infoForRemoteTab(withoutProfile).profile).toBe("pwsh");
  });
});
