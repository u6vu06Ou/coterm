import type { TerminalInfo } from "@shared/types";
import type { RemoteTerminalTab } from "./store";

const REMOTE_SHELL_PROFILES: ReadonlyArray<TerminalInfo["profile"]> = [
  "powershell", "cmd", "wsl", "pwsh", "zsh", "bash",
];

/** Present the daemon-reported profile in the same header used by local panes. */
export function infoForRemoteTab(tab: RemoteTerminalTab): TerminalInfo {
  const exited = tab.state === "exited" || tab.state === "lost";
  return {
    id: tab.key,
    projectId: `remote:${tab.machineId}`,
    profile: REMOTE_SHELL_PROFILES.find((profile) => profile === tab.profile) ?? "pwsh",
    title: tab.title,
    cwd: "",
    cols: tab.cols,
    rows: tab.rows,
    status: exited ? "exited" : "running",
    startedAt: tab.startedAt,
    closedAt: exited ? new Date().toISOString() : null,
    lastExitCode: tab.exitCode,
    isAgent: false,
    agentProfile: null,
    ownedByAgentApi: false,
    pid: 0,
    nativeSessionId: null,
    worktreeId: null,
    contextUsage: null,
  };
}
