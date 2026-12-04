// @vitest-environment node
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { RemoteApi } from "../../src/shared/remote";
import { createUnsupportedRemoteApi } from "../../src/shared/remote";
import {
  resetRemoteStore,
  resizeRemoteTerminalTab,
  useRemoteStore,
  type RemoteTerminalTab,
} from "../../src/renderer/src/remote/store";

function tab(patch: Partial<RemoteTerminalTab> = {}): RemoteTerminalTab {
  return {
    key: "remote:m1:t1",
    machineId: "m1",
    terminalId: "t1",
    title: "shell",
    machineName: "Work PC",
    color: "#38bdf8",
    desktop: false,
    cols: 120,
    rows: 32,
    state: "attached",
    exitCode: null,
    startedAt: "2026-11-29T00:00:00.000Z",
    ...patch,
  };
}

describe("resizeRemoteTerminalTab (phone-owned remote PTY geometry)", () => {
  let resize: ReturnType<typeof vi.fn>;

  beforeEach(() => {
    resize = vi.fn(() => Promise.resolve());
    const api: RemoteApi = { ...createUnsupportedRemoteApi(), resize } as RemoteApi;
    Object.defineProperty(globalThis, "window", {
      configurable: true,
      value: { aiTerminal: { isBrowser: true, remote: api } },
    });
    resetRemoteStore();
  });

  afterEach(() => {
    Reflect.deleteProperty(globalThis, "window");
  });

  it("resizes the daemon PTY and only then adopts the phone grid", async () => {
    useRemoteStore.setState({ tabs: [tab()] });
    await expect(resizeRemoteTerminalTab("remote:m1:t1", { cols: 38, rows: 25 })).resolves.toBe(true);
    expect(resize).toHaveBeenCalledWith("m1", "t1", 38, 25);
    expect(useRemoteStore.getState().tabs[0]).toMatchObject({ cols: 38, rows: 25 });
  });

  it("keeps the old grid when the daemon rejects the resize", async () => {
    resize.mockRejectedValueOnce(new Error("link down"));
    useRemoteStore.setState({ tabs: [tab()] });
    await expect(resizeRemoteTerminalTab("remote:m1:t1", { cols: 38, rows: 25 })).rejects.toThrow("link down");
    expect(useRemoteStore.getState().tabs[0]).toMatchObject({ cols: 120, rows: 32 });
  });

  it("never resizes a desktop-app PTY, a detached pane, or an unchanged grid", async () => {
    useRemoteStore.setState({
      tabs: [
        tab({ key: "remote:m1:desk", terminalId: "desk", desktop: true }),
        tab({ key: "remote:m1:gone", terminalId: "gone", state: "detached" }),
        tab({ key: "remote:m1:same", terminalId: "same", cols: 38, rows: 25 }),
      ],
    });
    await expect(resizeRemoteTerminalTab("remote:m1:desk", { cols: 38, rows: 25 })).resolves.toBe(false);
    await expect(resizeRemoteTerminalTab("remote:m1:gone", { cols: 38, rows: 25 })).resolves.toBe(false);
    await expect(resizeRemoteTerminalTab("remote:m1:same", { cols: 38, rows: 25 })).resolves.toBe(false);
    expect(resize).not.toHaveBeenCalled();
  });
});
