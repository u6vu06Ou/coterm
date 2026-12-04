// Provision and clean up one temporary remote daemon pairing for the real phone/web E2E.
// The Windows device and the running coterm-headless service are never changed.
import { execFileSync } from "node:child_process";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { randomUUID } from "node:crypto";
import { DatabaseSync } from "node:sqlite";

const [command, ...args] = process.argv.slice(2);
const baseUrl = command === "setup" ? args[0] || "" : "";
const userDataDir = command === "setup" ? args[1] || "" : "";
const setupPath = command === "setup" ? args[2] : args[0];
if (!["setup", "cleanup"].includes(command) || !setupPath) {
  throw new Error("Usage: node scripts/phone-remote-e2e-setup.mjs setup <base-url> <user-data-dir> <setup-file> | cleanup <setup-file>");
}
const login = "phone-e2e@example.invalid";

async function rpc(base, method, args = []) {
  const response = await fetch(`${base}/api/rpc`, {
    method: "POST",
    headers: {
      "content-type": "application/json",
      origin: base,
      "tailscale-user-login": login,
    },
    body: JSON.stringify({ method, args }),
  });
  const payload = await response.json();
  if (!response.ok || !payload.ok) throw new Error(`${method}: ${JSON.stringify(payload)}`);
  return payload.result;
}

async function removeMachine(setup) {
  const headers = { authorization: `Bearer ${setup.token}` };
  if (setup.terminalId) {
    // Closing a previously removed terminal is harmless during best-effort
    // cleanup, but still use the authenticated production route, never_admin.
    try {
      await rpc(setup.baseUrl, "remoteCloseTerminal", [{
        machineId: setup.machineId,
        terminalId: setup.terminalId,
      }]);
    } catch {
      // The test may already have closed the shell.
    }
  }
  const response = await fetch(`${setup.baseUrl}/api/v1/agent/remote/machines/${encodeURIComponent(setup.machineId)}`, {
    method: "DELETE",
    headers,
  });
  if (!response.ok) {
    // Some debug hosts serve the command bridge but not the optional Agent API
    // router. Use the same registered desktop command over authenticated RPC so
    // cleanup still revokes this test's device and never relies on /__admin.
    const body = await response.text();
    try {
      await rpc(setup.baseUrl, "remoteMachineRemove", [{ machineId: setup.machineId }]);
    } catch (error) {
      if (response.status !== 404) {
        throw new AggregateError([error], `Temporary machine cleanup returned ${response.status}: ${body}`);
      }
    }
  }
}

// projects:create only accepts a folder granted by the native picker, which a
// headless run cannot click. Seed one project row into THIS run's isolated
// user-data ledger (never the user's real database) for the local-pane test.
async function seedLocalProject(dataDir) {
  if (!/\/\.tmp\/phone-remote-e2e\.[^/]+\/user-data$/.test(dataDir)) {
    throw new Error(`Refusing to seed a project outside the isolated e2e user-data dir: ${dataDir}`);
  }
  const workspacePath = `${dataDir}/local-project`;
  await mkdir(workspacePath, { recursive: true });
  const db = new DatabaseSync(`${dataDir}/ai-terminal.sqlite`);
  try {
    const now = new Date().toISOString();
    const name = "Phone Local E2E";
    db.prepare("INSERT INTO projects (id, name, workspace_path, created_at, updated_at) VALUES (?, ?, ?, ?, ?)")
      .run(randomUUID(), name, workspacePath, now, now);
    return name;
  } finally {
    db.close();
  }
}

if (command === "cleanup") {
  const setup = JSON.parse(await readFile(setupPath, "utf8"));
  await removeMachine(setup);
} else {
  await rpc(baseUrl, "setSettings", [{ onboardingCompleted: true, agentApi: { enabled: true } }]);
  const token = (await readFile(`${userDataDir}/agent-api-token.txt`, "utf8")).trim();
  const localProjectName = await seedLocalProject(userDataDir);
  const headlessBin = process.env.COTERM_HEADLESS_BIN || "coterm-headless";
  const headlessDataDir = process.env.COTERM_HEADLESS_DATA_DIR
    || `${process.env.XDG_DATA_HOME || `${process.env.HOME}/.local/share`}/coterm-headless`;
  const headlessPort = process.env.COTERM_HEADLESS_PORT || "18420";
  const pairOutput = execFileSync(headlessBin, ["pair", "--port", headlessPort, "--data-dir", headlessDataDir], { encoding: "utf8" });
  const code = /Pairing code: ([A-Z0-9]{8})/.exec(pairOutput)?.[1];
  if (!code) throw new Error("The headless daemon did not return a valid temporary pairing code.");
  const machineName = `Phone E2E ${process.pid}`;
  const response = await fetch(`${baseUrl}/api/v1/agent/remote/machines`, {
    method: "POST",
    headers: { authorization: `Bearer ${token}`, "content-type": "application/json" },
    body: JSON.stringify({ name: machineName, sshHost: "localhost", port: Number(headlessPort), pairingCode: code }),
  });
  const payload = await response.json();
  if (!response.ok || !payload.ok) throw new Error(`Temporary machine pairing failed: ${JSON.stringify(payload)}`);
  const setup = {
    baseUrl,
    login,
    token,
    machineId: payload.machine.id,
    machineName,
    terminalId: null,
    localProjectName,
  };
  await writeFile(setupPath, `${JSON.stringify(setup, null, 2)}\n`, { mode: 0o600 });
  try {
    await rpc(baseUrl, "remoteListMachines", []);
  } catch (error) {
    await removeMachine(setup).catch(() => undefined);
    throw error;
  }
}
