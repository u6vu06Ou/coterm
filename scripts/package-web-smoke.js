// Exercise the packaged desktop's real HTTP/WebSocket operations. The Tailscale
// identity is synthetic loopback test input; no remote service is contacted.
import { writeFile } from "node:fs/promises";
import WebSocket from "ws";

const [baseUrl, reportPath] = process.argv.slice(2);
if (!baseUrl || !reportPath) {
  throw new Error("Usage: node scripts/package-web-smoke.js <loopback-base-url> <report-path>");
}

const login = "package-smoke@example.invalid";
const origin = baseUrl;
const checks = [];
const assert = (condition, message) => {
  if (!condition) throw new Error(message);
};
const pause = (milliseconds) => new Promise((resolve) => setTimeout(resolve, milliseconds));
const waitFor = async (description, predicate, timeout = 60_000) => {
  const deadline = Date.now() + timeout;
  let lastError;
  while (Date.now() < deadline) {
    try {
      const value = await predicate();
      if (value) return value;
    } catch (error) {
      lastError = error;
    }
    await pause(100);
  }
  throw new Error(`Timed out waiting for ${description}${lastError ? `: ${lastError.message}` : ""}`);
};

let socket;
try {
  const healthResponse = await fetch(`${baseUrl}/health`);
  assert(healthResponse.status === 200, `Packaged /health returned ${healthResponse.status}`);
  assert((await healthResponse.json()).status === "ok", "Packaged /health returned an invalid body");
  checks.push("packaged HTTP health responds on loopback");

  // Phone/web renderer: the bundle compiled into the executable is served
  // behind the same Tailscale identity gate as RPC (it was 401/404 before).
  const anonymousPage = await fetch(`${baseUrl}/`);
  assert(anonymousPage.status === 401, `Unauthenticated / returned ${anonymousPage.status}`);
  const pageResponse = await fetch(`${baseUrl}/`, { headers: { "tailscale-user-login": login } });
  assert(pageResponse.status === 200, `Packaged web renderer / returned ${pageResponse.status}`);
  assert((pageResponse.headers.get("content-type") ?? "").startsWith("text/html"),
    "Packaged web renderer / is not HTML");
  const page = await pageResponse.text();
  const scripts = [...page.matchAll(/<script[^>]+src="([^"]+)"/g)].map((match) => match[1]);
  assert(scripts.length > 0, "Packaged web renderer page references no script");
  for (const script of scripts) {
    const scriptResponse = await fetch(new URL(script, `${baseUrl}/`), {
      headers: { "tailscale-user-login": login },
    });
    assert(scriptResponse.status === 200, `Packaged renderer script ${script} returned ${scriptResponse.status}`);
    assert((scriptResponse.headers.get("content-type") ?? "").includes("javascript"),
      `Packaged renderer script ${script} has the wrong content type`);
  }
  checks.push("packaged web renderer page and scripts load behind the Tailscale identity");

  // Methods without a dedicated web handler reach the desktop command handlers.
  const settingsResponse = await fetch(`${baseUrl}/api/rpc`, {
    method: "POST",
    headers: { "content-type": "application/json", origin, "tailscale-user-login": login },
    body: JSON.stringify({ method: "getSettings", args: [] }),
  });
  const settingsBody = await settingsResponse.json();
  assert(settingsResponse.status === 200 && settingsBody.ok === true && typeof settingsBody.result === "object",
    `Packaged HTTP getSettings failed: ${settingsResponse.status} ${JSON.stringify(settingsBody).slice(0, 200)}`);
  checks.push("authenticated HTTP RPC reaches desktop command handlers (getSettings)");

  const rpcResponse = await fetch(`${baseUrl}/api/rpc`, {
    method: "POST",
    headers: {
      "content-type": "application/json",
      origin,
      "tailscale-user-login": login,
    },
    body: JSON.stringify({ method: "bootstrap", args: [] }),
  });
  assert(rpcResponse.status === 200, `Packaged /api/rpc returned ${rpcResponse.status}`);
  const rpcBody = await rpcResponse.json();
  assert(rpcBody.ok === true, `Packaged HTTP bootstrap failed: ${JSON.stringify(rpcBody)}`);
  const project = rpcBody.result.projects.find((item) => item.name === "Tauri Acceptance 2048");
  assert(project, "Packaged HTTP bootstrap did not read the synthetic SQLite project");
  assert(rpcBody.result.conversations.some((item) => item.name === "Persisted Conversation 2048"),
    "Packaged HTTP bootstrap did not read the synthetic SQLite conversation");
  checks.push("authenticated HTTP RPC reads the desktop SQLite workspace");

  socket = new WebSocket(`${baseUrl.replace(/^http:/, "ws:")}/live`, {
    origin,
    headers: { "tailscale-user-login": login },
  });
  const pending = new Map();
  const messageTypes = new Set();
  socket.on("message", (raw) => {
    const message = JSON.parse(raw.toString());
    messageTypes.add(message.type);
    if (message.type !== "rpc" || typeof message.id !== "string") return;
    const waiter = pending.get(message.id);
    if (!waiter) return;
    pending.delete(message.id);
    if (message.ok === true) waiter.resolve(message.result);
    else waiter.reject(new Error(`WebSocket RPC failed: ${JSON.stringify(message)}`));
  });
  await new Promise((resolve, reject) => {
    socket.once("open", resolve);
    socket.once("error", reject);
  });
  let sequence = 0;
  const rpc = (method, args = []) => new Promise((resolve, reject) => {
    const id = `package-smoke-${sequence += 1}`;
    const timer = setTimeout(() => {
      pending.delete(id);
      reject(new Error(`WebSocket RPC timed out: ${method}`));
    }, 15_000);
    pending.set(id, {
      resolve: (value) => { clearTimeout(timer); resolve(value); },
      reject: (error) => { clearTimeout(timer); reject(error); },
    });
    socket.send(JSON.stringify({ type: "rpc", id, method, args }));
  });

  const layout = await waitFor("two real dock terminals over WebSocket RPC", async () => {
    const current = await rpc("getDockLayout");
    return current.tiles.length === 2 ? current : null;
  });
  assert(layout.tiles.every((tile) => typeof tile.terminalId === "string" && tile.terminalId),
    "WebSocket dock response contains an invalid terminal identity");
  checks.push("authenticated live WebSocket RPC reads the split desktop dock");

  await waitFor("real PTY output in packaged WebSocket workspace replay", async () => {
    const workspace = await rpc("getTerminalWorkspace", [project.id]);
    return workspace?.terminals?.length === 2
      && Object.values(workspace.scrollback ?? {}).some((text) => text.includes("COTERM_E2E_PTY_READY_2048"))
      ? workspace
      : null;
  });
  assert(messageTypes.has("dockLayout") || messageTypes.has("terminalData"),
    "Live WebSocket did not hydrate dock or terminal data");
  checks.push("live WebSocket replay includes real bash PTY output");
  assert(checks.length === 6, "The packaged web acceptance scenario was incomplete");
  await writeFile(reportPath, `${JSON.stringify({ ok: true, checks }, null, 2)}\n`);
  console.log("PASS: packaged HTTP and live WebSocket use the real desktop workspace and PTY");
} catch (error) {
  await writeFile(reportPath, `${JSON.stringify({ ok: false, checks, error: error.message }, null, 2)}\n`);
  throw error;
} finally {
  socket?.close();
}
