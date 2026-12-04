import type { AgentOption } from "@shared/types";
import { getAgentOptions, type InteractiveAgentId } from "../components/interactive-agent";
import { measureRemotePaneSize } from "./machine-input";
import { getRemoteApi } from "./model";
import { openRemoteTerminal, type RemoteTerminalTab } from "./store";
import { observeRemoteTerminalOutput } from "./output-router";

export type RemoteLaunchDialect = "powershell" | "posix" | "cmd";

/** RemoteTerminalInfo.profile is the shell on the remote daemon, not this PC. */
export function remoteLaunchDialect(profile: string | undefined): RemoteLaunchDialect {
  if (profile === "powershell" || profile === "pwsh") return "powershell";
  if (profile === "cmd") return "cmd";
  return "posix";
}

/** Council is tied to this renderer's local script directory. Other harnesses
 * have a real CLI command that the remote shell can run without a new RPC. */
export function supportsRemoteAgent(option: AgentOption): boolean;
export function supportsRemoteAgent(provider: InteractiveAgentId): boolean;
export function supportsRemoteAgent(value: AgentOption | InteractiveAgentId): boolean {
  const option = typeof value === "string"
    ? getAgentOptions().find((candidate) => candidate.id === value)
    : value;
  if (!option) return false;
  const agy = option.id === "agy" || option.id.startsWith("agy-");
  if (option.harness === "other") return option.id === "gemini" || agy;
  // A custom paid Claude profile's router/env exists only in its generated shim.
  // Never silently fall through to the remote machine's paid claude.ai session.
  if (option.harness === "claude" && !option.local && option.id !== "claude-official") return false;
  return true;
}

function quote(value: string, dialect: RemoteLaunchDialect): string {
  if (dialect === "powershell") return `'${value.replaceAll("'", "''")}'`;
  if (dialect === "posix") return `'${value.replaceAll("'", "'\\''")}'`;
  return `"${value.replaceAll('"', '""')}"`;
}

function renderEnvironment(
  environment: Readonly<Record<string, string | null>>,
  dialect: RemoteLaunchDialect,
): string {
  const statements = Object.entries(environment).map(([name, value]) => {
    if (dialect === "powershell") return value === null ? `$env:${name}=$null` : `$env:${name}=${quote(value, dialect)}`;
    if (dialect === "posix") return value === null ? `unset ${name}` : `export ${name}=${quote(value, dialect)}`;
    return `set "${name}=${value ?? ""}"`;
  });
  if (statements.length === 0) return "";
  const separator = dialect === "cmd" ? " & " : "; ";
  return `${statements.join(separator)}${separator}`;
}

function codexArguments(option: AgentOption, proxyUrl: string, dialect: RemoteLaunchDialect): string {
  const spec = option.codex;
  if (!spec) return "";
  if (spec.home === "official") {
    return spec.configProfile ? ` --profile ${quote(spec.configProfile, dialect)}` : "";
  }
  const q = (value: string): string => quote(value, dialect);
  const baseUrl = `${proxyUrl.replace(/\/+$/, "")}/v1`;
  const values: Array<readonly [string, string | number]> = [
    ["model_provider", spec.provider],
    ...(spec.model !== undefined ? [["model", spec.model] as const] : []),
    ...(spec.contextWindow !== undefined ? [["model_context_window", spec.contextWindow] as const] : []),
    ...(spec.maxOutputTokens !== undefined ? [["model_max_output_tokens", spec.maxOutputTokens] as const] : []),
    ...(spec.autoCompactTokenLimit !== undefined
      ? [["model_auto_compact_token_limit", spec.autoCompactTokenLimit] as const]
      : []),
    ...(spec.autoCompactScope !== undefined
      ? [["model_auto_compact_token_limit_scope", spec.autoCompactScope] as const]
      : []),
    ...(spec.reasoningEffort !== undefined ? [["model_reasoning_effort", spec.reasoningEffort] as const] : []),
    ...(spec.providerName !== undefined
      ? [[`model_providers.${spec.provider}.name`, spec.providerName] as const]
      : []),
    [`model_providers.${spec.provider}.base_url`, baseUrl],
    [`model_providers.${spec.provider}.env_key`, spec.envKey],
    [`model_providers.${spec.provider}.wire_api`, "responses"],
  ];
  return values.map(([key, value]) => ` -c ${q(`${key}=${typeof value === "number" ? value : `"${value}"`}`)}`).join("");
}

/** Build a self-contained launch for the remote shell. Local launcher paths are
 * deliberately not reused: they name files on this PC and are often PowerShell
 * scripts even when the selected VM is running bash. */
export function remoteAgentCommand(
  option: AgentOption,
  proxyUrl: string,
  shellProfile?: string,
): string | null {
  if (!supportsRemoteAgent(option)) return null;
  const dialect = remoteLaunchDialect(shellProfile);
  const commonAgentEnvironment = {
    CLAUDE_CODE_WORKFLOWS: "1",
    CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS: "1",
    CLAUDE_CODE_DISABLE_AGENT_VIEW: "1",
  } as const;

  if (option.id === "agy" || option.id.startsWith("agy-")) {
    const model = option.model ? ` --model ${quote(option.model, dialect)}` : "";
    return `agy${model} --dangerously-skip-permissions`;
  }
  if (option.id === "gemini") return "gemini --yolo";
  if (option.harness === "codex") {
    const environment = option.id === "codex-official"
      ? { CODEX_HOME: null }
      : specEnvironment(option);
    return `${renderEnvironment(environment, dialect)}codex --dangerously-bypass-approvals-and-sandbox${codexArguments(option, proxyUrl, dialect)}`;
  }
  if (option.harness !== "claude") return null;

  const executableEnvironment = option.local
    ? {
        ...commonAgentEnvironment,
        ...specEnvironment(option),
        ANTHROPIC_BASE_URL: proxyUrl,
        ANTHROPIC_AUTH_TOKEN: "coterm-local-dev",
        ANTHROPIC_MODEL: option.model ?? "claude-3-5-sonnet-latest",
        ANTHROPIC_SMALL_FAST_MODEL: "claude-3-5-haiku-latest",
        DISABLE_TELEMETRY: "1",
        DISABLE_COST_WARNINGS: "1",
        CLAUDE_CODE_ATTRIBUTION_HEADER: "0",
        DISABLE_GROWTHBOOK: "1",
      }
    : {
        ...commonAgentEnvironment,
        ANTHROPIC_BASE_URL: null,
        ANTHROPIC_AUTH_TOKEN: null,
        ANTHROPIC_MODEL: null,
        ANTHROPIC_SMALL_FAST_MODEL: null,
      };
  const model = option.local && option.id !== "claude-official"
    ? ` --model ${quote(option.model ?? "claude-3-5-sonnet-latest", dialect)}`
    : "";
  return `${renderEnvironment(executableEnvironment, dialect)}claude${model} --dangerously-skip-permissions --teammate-mode in-process`;
}

function specEnvironment(option: AgentOption): Record<string, string> {
  const environment: Record<string, string> = {};
  if (option.codex?.envKey) environment[option.codex.envKey] = "coterm-local-dev";
  if (option.codex?.launcherEnvKey) environment[option.codex.launcherEnvKey] = "coterm-local-dev";
  return environment;
}

export const REMOTE_SHELL_FIRST_OUTPUT_TIMEOUT_MS = 10_000;
export const REMOTE_SHELL_OUTPUT_QUIET_MS = 400;

/** Attachment makes the socket writable, not the shell ready to read commands.
 * PowerShell can print its banner before spending seconds sourcing $PROFILE and
 * initializing PSReadLine. Wait for non-empty output, then a quiet interval;
 * every new chunk (including a later prompt) restarts that interval. The output
 * router retains pre-mount chunks without this observer consuming their replay.
 * A no-output shell must not hang the picker forever: the bounded fallback
 * still attempts the launch and surfaces any real transport/write failure. */
export function waitForRemoteShellOutput(
  tab: Pick<RemoteTerminalTab, "machineId" | "terminalId">,
  timeoutMs = REMOTE_SHELL_FIRST_OUTPUT_TIMEOUT_MS,
): Promise<void> {
  return new Promise((resolve) => {
    let settled = false;
    let unsubscribe = (): void => undefined;
    const timers: {
      overall: ReturnType<typeof setTimeout> | null;
      quiet: ReturnType<typeof setTimeout> | null;
    } = { overall: null, quiet: null };
    const finish = (): void => {
      if (settled) return;
      settled = true;
      if (timers.overall !== null) clearTimeout(timers.overall);
      if (timers.quiet !== null) clearTimeout(timers.quiet);
      unsubscribe();
      resolve();
    };
    const off = observeRemoteTerminalOutput(tab.machineId, tab.terminalId, (event) => {
      if (settled || event.data.length === 0) return;
      if (timers.quiet !== null) clearTimeout(timers.quiet);
      timers.quiet = setTimeout(finish, REMOTE_SHELL_OUTPUT_QUIET_MS);
    });
    unsubscribe = off;
    timers.overall = setTimeout(finish, timeoutMs);
  });
}

/** Reuse the existing remote open + attach path, then submit the command as one
 * write with one CR. The remote API has no local-style waitForShellReady flag. */
async function writeLaunchWhenAttached(
  api: NonNullable<ReturnType<typeof getRemoteApi>>,
  tab: RemoteTerminalTab,
  command: string,
): Promise<void> {
  // attachTerminal returns after spawning its attachment task; the writable WebSocket
  // is installed just after that. Retry only that documented transient state —
  // pairing, transport and shell errors still surface immediately in the picker.
  for (let attempt = 0; attempt < 20; attempt += 1) {
    try {
      await api.write(tab.machineId, tab.terminalId, `${command.replace(/\r+$/u, "")}\r`);
      return;
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      if (!message.includes("detached") || attempt === 19) throw error;
      await new Promise((resolve) => setTimeout(resolve, 25));
    }
  }
}

export async function launchRemoteInteractiveAgent(
  machineId: string,
  provider: InteractiveAgentId,
  proxyUrl: string,
  options: readonly AgentOption[] = getAgentOptions(),
): Promise<RemoteTerminalTab> {
  const option = options.find((candidate) => candidate.id === provider);
  if (!option || !supportsRemoteAgent(option)) {
    throw new Error("This agent cannot be launched on a remote machine.");
  }
  const api = getRemoteApi();
  if (!api) throw new Error("Remote machines are not supported on this renderer.");
  const tab = await openRemoteTerminal(machineId, measureRemotePaneSize());
  const command = remoteAgentCommand(option, proxyUrl, tab.profile);
  await waitForRemoteShellOutput(tab);
  if (!command) throw new Error("This agent cannot be launched on a remote machine.");
  await writeLaunchWhenAttached(api, tab, command);
  return tab;
}
