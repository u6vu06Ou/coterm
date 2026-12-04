import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { spawnSync } from "node:child_process";
import readline from "node:readline";
import { PassThrough } from "node:stream";
import test from "node:test";
import { fileURLToPath } from "node:url";

import { BROWSER_SIDECAR_PROTOCOL_VERSION, runBrowserSidecar } from "./browser-sidecar.mjs";

const listAction = {
  id: "session.list",
  dispatch: (runtime) => runtime.listSessions(),
};

async function withDefaultRuntime(hostCallbacks, port, run) {
  const { createDefaultRuntime } = await import("../out/browser-sidecar.mjs");
  const names = ["COTERM_BROWSER_USER_DATA_DIR", "COTERM_BROWSER_WORKSPACE_ROOT", "COTERM_BROWSER_PORT"];
  const previous = new Map(names.map((name) => [name, process.env[name]]));
  const root = fileURLToPath(new URL(`../target/browser-runtime-callback-tests/${randomUUID()}/`, import.meta.url));
  process.env.COTERM_BROWSER_USER_DATA_DIR = root;
  process.env.COTERM_BROWSER_WORKSPACE_ROOT = root;
  if (port === undefined) delete process.env.COTERM_BROWSER_PORT;
  else process.env.COTERM_BROWSER_PORT = port;
  let runtime;
  try {
    runtime = await createDefaultRuntime(hostCallbacks);
    await run(runtime);
  } finally {
    if (runtime) {
      // Tests inject only the page-shaped objects needed by offline methods;
      // never ask dispose() to treat those fakes as live Playwright sessions.
      runtime.sessions.clear();
      await runtime.dispose();
    }
    for (const [name, value] of previous) {
      if (value === undefined) delete process.env[name];
      else process.env[name] = value;
    }
  }
}

function harness({ runtime, actions = [listAction] }) {
  const input = new PassThrough();
  const output = new PassThrough();
  const lines = readline.createInterface({ input: output, crlfDelay: Infinity });
  const replies = lines[Symbol.asyncIterator]();
  let factoryCalls = 0;
  let transcript = "";
  output.on("data", (chunk) => {
    transcript += chunk.toString("utf8");
  });
  const running = runBrowserSidecar({
    input,
    output,
    actions,
    runtimeFactory: (callbacks) => {
      factoryCalls += 1;
      return typeof runtime === "function" ? runtime(callbacks) : runtime;
    },
  });
  const send = (message) => input.write(`${JSON.stringify(message)}\n`);
  const execute = (action, value = {}) => {
    const id = randomUUID();
    send({ protocol: BROWSER_SIDECAR_PROTOCOL_VERSION, op: "execute", id, action, input: value });
    return id;
  };
  const next = async () => {
    const reply = await replies.next();
    assert.equal(reply.done, false);
    return JSON.parse(reply.value);
  };
  const close = async () => {
    input.end();
    const exitCode = await running;
    lines.close();
    return exitCode;
  };
  return { input, send, execute, next, close, factoryCalls: () => factoryCalls, transcript: () => transcript };
}

test("typed NDJSON entry executes fixed actions sequentially and disposes once on EOF", { timeout: 5_000 }, async () => {
  const calls = [];
  let disposed = 0;
  const h = harness({
    runtime: {
      listSessions(value) {
        calls.push(value);
        return [{ sessionId: "中文🙂", sequence: calls.length }];
      },
      async dispose() {
        disposed += 1;
      },
    },
  });
  const first = h.execute("session.list");
  const second = h.execute("session.list");
  assert.deepEqual(await h.next(), {
    id: first,
    ok: true,
    result: [{ sessionId: "中文🙂", sequence: 1 }],
  });
  assert.deepEqual(await h.next(), {
    id: second,
    ok: true,
    result: [{ sessionId: "中文🙂", sequence: 2 }],
  });
  assert.equal(h.factoryCalls(), 1);
  assert.equal(await h.close(), 0);
  assert.equal(disposed, 1);
});

test("unknown actions, composites and malformed requests never reach the runtime", { timeout: 5_000 }, async () => {
  let called = 0;
  const h = harness({
    actions: [listAction, { id: "page.batch", composite: "batch", dispatch: () => assert.fail() }],
    runtime: {
      listSessions() {
        called += 1;
        return [];
      },
    },
  });
  const unknown = h.execute("node.import", { module: "file:///tmp/not-allowed.mjs" });
  assert.deepEqual(await h.next(), {
    id: unknown,
    ok: false,
    error: { code: "invalid_input", message: "Unsupported browser action." },
  });
  const composite = h.execute("page.batch");
  assert.deepEqual(await h.next(), {
    id: composite,
    ok: false,
    error: { code: "invalid_input", message: "Composite browser actions stay in the native dispatcher." },
  });
  const wrongOperation = randomUUID();
  h.send({ protocol: BROWSER_SIDECAR_PROTOCOL_VERSION, op: "import", id: wrongOperation, action: "session.list", input: {} });
  assert.deepEqual(await h.next(), {
    id: wrongOperation,
    ok: false,
    error: { code: "invalid_input", message: "Invalid browser sidecar request." },
  });
  const listed = h.execute("session.list");
  assert.equal((await h.next()).id, listed);
  assert.equal(called, 1);
  assert.equal(h.factoryCalls(), 1);
  assert.equal(await h.close(), 0);
});

test("typed errors retain codes while unexpected failures never leak raw messages", { timeout: 5_000 }, async () => {
  const actions = [
    {
      id: "typed.failure",
      dispatch() {
        const error = new Error("private host path must not cross the protocol");
        error.name = "BrowserServiceError";
        error.code = "policy_denied";
        error.message = "Navigation blocked by browser policy.";
        throw error;
      },
    },
    {
      id: "busy.failure",
      dispatch() {
        const error = new Error("private lease details");
        error.name = "BrowserServiceError";
        error.code = "busy";
        error.retryAfterMs = 1_500;
        throw error;
      },
    },
    {
      id: "wall.failure",
      dispatch() {
        const error = new Error("private wall details");
        error.name = "BrowserServiceError";
        error.code = "captcha_wall";
        error.host = "example.com:443";
        error.suggestion = [
          "https://lite.duckduckgo.com/lite/?q=",
          "https://attacker.invalid/steal",
        ];
        throw error;
      },
    },
    {
      id: "schema.failure",
      dispatch() {
        const error = new Error("raw schema details stay private");
        error.name = "ZodError";
        throw error;
      },
    },
    {
      id: "unexpected.failure",
      dispatch() {
        throw new Error("private host path must not cross the protocol");
      },
    },
  ];
  const h = harness({ runtime: {}, actions });
  const typed = h.execute("typed.failure");
  assert.deepEqual(await h.next(), {
    id: typed,
    ok: false,
    error: { code: "policy_denied", message: "Browser action was denied by policy." },
  });
  const busy = h.execute("busy.failure");
  assert.deepEqual(await h.next(), {
    id: busy,
    ok: false,
    error: { code: "busy", message: "Browser runtime is busy.", retryAfterMs: 1_500 },
  });
  const wall = h.execute("wall.failure");
  assert.deepEqual(await h.next(), {
    id: wall,
    ok: false,
    error: {
      code: "captcha_wall",
      message: "Browser navigation encountered a captcha wall.",
      host: "example.com:443",
      suggestion: ["https://lite.duckduckgo.com/lite/?q="],
    },
  });
  const schema = h.execute("schema.failure");
  assert.deepEqual(await h.next(), {
    id: schema,
    ok: false,
    error: { code: "invalid_input", message: "Browser action input is invalid." },
  });
  const unexpected = h.execute("unexpected.failure");
  assert.deepEqual(await h.next(), {
    id: unexpected,
    ok: false,
    error: { code: "browser_crashed", message: "Browser sidecar action failed." },
  });
  assert.equal(await h.close(), 0);
});

test("undefined, non-serializable and oversized results produce bounded protocol responses", { timeout: 5_000 }, async () => {
  const actions = [
    { id: "undefined", dispatch: () => undefined },
    { id: "bigint", dispatch: () => ({ value: 1n }) },
    { id: "oversized", dispatch: () => "x".repeat(1_000_000) },
  ];
  const h = harness({ runtime: {}, actions });
  const missing = h.execute("undefined");
  assert.deepEqual(await h.next(), { id: missing, ok: true, result: null });
  const bigint = h.execute("bigint");
  assert.deepEqual(await h.next(), {
    id: bigint,
    ok: false,
    error: { code: "internal_error", message: "Browser sidecar result could not be serialized." },
  });
  const oversized = h.execute("oversized");
  assert.deepEqual(await h.next(), {
    id: oversized,
    ok: false,
    error: { code: "internal_error", message: "Browser sidecar result exceeds the protocol limit." },
  });
  assert.equal(await h.close(), 0);
});

test("oversized input lines terminate without executing an action", { timeout: 5_000 }, async () => {
  let called = 0;
  const h = harness({
    runtime: {
      listSessions() {
        called += 1;
        return [];
      },
    },
  });
  h.input.write(`${"x".repeat(1_000_001)}\n`);
  assert.equal(await h.close(), 1);
  assert.equal(called, 0);
  assert.equal(h.factoryCalls(), 0);
});

test("host callbacks preserve approval state, secret semantics, and session revocation", { timeout: 5_000 }, async () => {
  const reference = `secret://${randomUUID()}`;
  const plaintext = "sidecar-only-secret-value";
  const h = harness({
    runtime: (callbacks) => ({
      async fill(input) {
        const approved = await callbacks.requestApproval({
          action: "fill",
          level: 3,
          sessionId: "session-1",
          pageId: "page-1",
          origin: "https://example.com",
          previewScript: "document.activeElement.type",
          previewTruncated: false,
        });
        if (!approved) throw new Error("test action was denied");
        const value = await callbacks.resolveSecret(input.secretRef);
        assert.equal(value, plaintext);
        return { filled: true, approvalGranted: callbacks.isSessionApprovalGranted("session-1") };
      },
      listSessions() {
        return [{ id: "session-1", approvalGranted: callbacks.isSessionApprovalGranted("session-1") }];
      },
      async closeSession(sessionId) {
        callbacks.onSessionClosed(sessionId);
      },
    }),
    actions: [
      { id: "page.fill", dispatch: (runtime, input) => runtime.fill(input) },
      { id: "session.list", dispatch: (runtime, input) => runtime.listSessions(input) },
      { id: "session.close", dispatch: (runtime, input) => runtime.closeSession(input.sessionId) },
    ],
  });
  const respond = (request, result) => h.send({
    protocol: BROWSER_SIDECAR_PROTOCOL_VERSION,
    op: "host.callback.result",
    id: request.id,
    ok: true,
    result,
  });

  const fill = h.execute("page.fill", { pageId: "page-1", secretRef: reference });
  const approval = await h.next();
  assert.equal(approval.protocol, BROWSER_SIDECAR_PROTOCOL_VERSION);
  assert.equal(approval.op, "host.callback");
  assert.equal(approval.callId, fill);
  assert.equal(approval.kind, "approval");
  assert.equal(approval.input.action, "fill");
  assert.equal(approval.input.previewScript, "document.activeElement.type");
  respond(approval, { approved: true, sessionGranted: true });

  const resolve = await h.next();
  assert.equal(resolve.callId, fill);
  assert.equal(resolve.kind, "secretResolve");
  assert.deepEqual(resolve.input, { secretRef: reference });
  respond(resolve, plaintext);
  assert.deepEqual(await h.next(), {
    id: fill,
    ok: true,
    result: { filled: true, approvalGranted: true },
  });

  const listed = h.execute("session.list");
  assert.deepEqual(await h.next(), {
    id: listed,
    ok: true,
    result: [{ id: "session-1", approvalGranted: true }],
  });

  const closed = h.execute("session.close", { sessionId: "session-1" });
  const closedCallback = await h.next();
  assert.equal(closedCallback.kind, "sessionClosed");
  assert.equal(closedCallback.callId, closed);
  assert.deepEqual(closedCallback.input, { sessionId: "session-1" });
  respond(closedCallback, null);
  assert.deepEqual(await h.next(), { id: closed, ok: true, result: null });
  assert.equal(await h.close(), 0);
  assert.ok(!h.transcript().includes(plaintext), "resolved secret plaintext must never enter stdout");
});

test("batch fill uses the one-shot secret callback rather than resolve", { timeout: 5_000 }, async () => {
  const reference = `secret://${randomUUID()}`;
  let consumed = 0;
  const h = harness({
    runtime: (callbacks) => ({
      async batchFill(input) {
        const value = await callbacks.consumeSecret(input.fields[0].secretRef);
        consumed += 1;
        assert.equal(value, "one-shot-secret");
        return { ok: true };
      },
    }),
    actions: [{ id: "page.batchFill", dispatch: (runtime, input) => runtime.batchFill(input) }],
  });
  const execute = h.execute("page.batchFill", {
    pageId: "page-1",
    fields: [{ target: { strategy: "css", selector: "input" }, secretRef: reference }],
  });
  const callback = await h.next();
  assert.equal(callback.kind, "secretConsume");
  assert.equal(callback.callId, execute);
  h.send({
    protocol: BROWSER_SIDECAR_PROTOCOL_VERSION,
    op: "host.callback.result",
    id: callback.id,
    ok: true,
    result: "one-shot-secret",
  });
  assert.deepEqual(await h.next(), { id: execute, ok: true, result: { ok: true } });
  assert.equal(consumed, 1);
  assert.equal(await h.close(), 0);
});

test("typed artifact callbacks carry paths, arrays, preview and saved-event null results", { timeout: 5_000 }, async () => {
  const h = harness({
    runtime: (callbacks) => ({
      async work() {
        const saved = await callbacks.artifactSave({ projectId: null, document: { text: "native" }, format: "markdown" });
        const screenshot = await callbacks.artifactScreenshot({
          data: Buffer.from("png").toString("base64"), pageUrl: "https://example.com", title: "Page", extension: "png",
        });
        const search = await callbacks.artifactSearch({ query: "native", projectId: null });
        const related = await callbacks.artifactRelated({ url: "https://example.com", sameHostOnly: true });
        const preview = await callbacks.previewLocalFile({ path: "/workspace/page.html" });
        await callbacks.artifactSaved({ path: screenshot, pageUrl: "https://example.com", title: "Page", savedAt: new Date().toISOString() });
        return { saved, screenshot, search, related, preview };
      },
    }),
    actions: [{ id: "artifact.work", dispatch: (runtime) => runtime.work() }],
  });
  const execute = h.execute("artifact.work");
  const expected = [
    ["artifactSave", "/native/doc.md"],
    ["artifactScreenshot", "/native/shot.png"],
    ["artifactSearch", [{ path: "/native/doc.md", snippet: "native" }]],
    ["artifactRelated", [{ url: "https://example.com/linked", direction: "out" }]],
    ["previewLocalFile", { url: "http://127.0.0.1:18765/artifact-preview/token/page.html" }],
    ["artifactSaved", null],
  ];
  for (const [kind, result] of expected) {
    const callback = await h.next();
    assert.equal(callback.op, "host.callback");
    assert.equal(callback.kind, kind);
    assert.equal(callback.callId, execute);
    h.send({ protocol: BROWSER_SIDECAR_PROTOCOL_VERSION, op: "host.callback.result", id: callback.id, ok: true, result });
  }
  const final = await h.next();
  assert.equal(final.id, execute);
  assert.equal(final.ok, true);
  assert.equal(final.result.saved, "/native/doc.md");
  assert.equal(final.result.screenshot, "/native/shot.png");
  assert.deepEqual(final.result.search, expected[2][1]);
  assert.deepEqual(final.result.related, expected[3][1]);
  assert.deepEqual(final.result.preview, expected[4][1]);
  assert.equal(await h.close(), 0);
});

test("large document and base64 screenshot callbacks use only the 16 MB artifact allowance", { timeout: 5_000 }, async () => {
  const h = harness({
    runtime: (callbacks) => ({
      async save() {
        const documentPath = await callbacks.artifactSave({
          projectId: null, format: "markdown", document: { text: "d".repeat(1_100_000) },
        });
        const image = Buffer.alloc(1_100_000, 7);
        const screenshotPath = await callbacks.artifactScreenshot({
          data: image.toString("base64"), pageUrl: "https://example.com", title: "Large", extension: "png",
        });
        return { documentPath, screenshotPath };
      },
    }),
    actions: [{ id: "artifact.large", dispatch: (runtime) => runtime.save() }],
  });
  const execute = h.execute("artifact.large");
  const document = await h.next();
  assert.equal(document.kind, "artifactSave");
  assert.ok(Buffer.byteLength(JSON.stringify(document), "utf8") > 1_000_000);
  h.send({ protocol: BROWSER_SIDECAR_PROTOCOL_VERSION, op: "host.callback.result", id: document.id, ok: true, result: "/native/large.md" });
  const screenshot = await h.next();
  assert.equal(screenshot.kind, "artifactScreenshot");
  assert.ok(Buffer.byteLength(JSON.stringify(screenshot), "utf8") > 1_000_000);
  assert.ok(Buffer.byteLength(JSON.stringify(screenshot), "utf8") < 16_000_000);
  h.send({ protocol: BROWSER_SIDECAR_PROTOCOL_VERSION, op: "host.callback.result", id: screenshot.id, ok: true, result: "/native/large.png" });
  assert.deepEqual(await h.next(), {
    id: execute, ok: true, result: { documentPath: "/native/large.md", screenshotPath: "/native/large.png" },
  });
  assert.equal(await h.close(), 0);
});

test("non-artifact host callbacks retain the one MB outbound limit", { timeout: 5_000 }, async () => {
  const h = harness({
    runtime: (callbacks) => ({
      work: () => callbacks.artifactRelated({ query: "x".repeat(1_000_000), sameHostOnly: true }),
    }),
    actions: [{ id: "artifact.oversized", dispatch: (runtime) => runtime.work() }],
  });
  h.execute("artifact.oversized");
  assert.equal(await h.close(), 1);
  assert.equal(h.transcript(), "");
});

test("artifact host callback results reject mismatched or non-strict shapes", { timeout: 10_000 }, async (t) => {
  const cases = [
    ["artifactSave", {}, null],
    ["artifactScreenshot", {}, { path: "/native/shot.png" }],
    ["artifactSearch", {}, { 0: "not-an-array" }],
    ["artifactRelated", {}, { url: "https://example.com" }],
    ["previewLocalFile", { path: "/workspace/page.html" }, { url: "http://127.0.0.1/preview", extra: true }],
    ["artifactSaved", { path: "/native/shot.png" }, { emitted: true }],
    ["artifactAddDocument", {}, "unexpected-non-null-result"],
  ];
  for (const [kind, input, result] of cases) {
    await t.test(kind, async () => {
      const h = harness({
        runtime: (callbacks) => ({ work: () => callbacks[kind](input) }),
        actions: [{ id: "artifact.invalidResult", dispatch: (runtime) => runtime.work() }],
      });
      h.execute("artifact.invalidResult");
      const callback = await h.next();
      assert.equal(callback.kind, kind);
      h.send({ protocol: BROWSER_SIDECAR_PROTOCOL_VERSION, op: "host.callback.result", id: callback.id, ok: true, result });
      assert.equal(await h.close(), 1);
    });
  }
});

test("a full execute queue still consumes the active action's callback response", { timeout: 5_000 }, async () => {
  const h = harness({
    runtime: (callbacks) => {
      let calls = 0;
      return {
        async listSessions() {
          calls += 1;
          if (calls === 1) {
            const approved = await callbacks.requestApproval({
              action: "listSessions", level: 1, sessionId: "s", pageId: "p", origin: "https://example.com",
            });
            assert.equal(approved, true);
          }
          return [];
        },
      };
    },
  });
  const ids = Array.from({ length: 33 }, () => h.execute("session.list"));
  const approval = await h.next();
  assert.equal(approval.kind, "approval");
  h.send({
    protocol: BROWSER_SIDECAR_PROTOCOL_VERSION,
    op: "host.callback.result",
    id: approval.id,
    ok: true,
    result: { approved: true, sessionGranted: false },
  });
  const replies = new Set();
  for (let index = 0; index < ids.length; index += 1) {
    const reply = await h.next();
    assert.equal(reply.ok, true);
    replies.add(reply.id);
  }
  assert.deepEqual(replies, new Set(ids));
  assert.equal(await h.close(), 0);
});

test("excess queued executes fail closed instead of starving callback input", { timeout: 2_000 }, async () => {
  const h = harness({
    runtime: (callbacks) => ({
      async listSessions() {
        await callbacks.requestApproval({
          action: "listSessions", level: 1, sessionId: "s", pageId: "p", origin: "https://example.com",
        });
        return [];
      },
    }),
  });
  for (let index = 0; index < 34; index += 1) h.execute("session.list");
  assert.equal(await h.close(), 1);
});

test("idle session revocation is delivered before the next runtime action", { timeout: 5_000 }, async () => {
  let callbacks;
  let listCalls = 0;
  const h = harness({
    runtime: (hooks) => {
      callbacks = hooks;
      return {
        listSessions() {
          listCalls += 1;
          return [];
        },
      };
    },
  });
  const initial = h.execute("session.list");
  assert.deepEqual(await h.next(), { id: initial, ok: true, result: [] });
  callbacks.onSessionClosed("idle-session");
  const listed = h.execute("session.list");
  const closed = await h.next();
  assert.equal(closed.op, "host.callback");
  assert.equal(closed.kind, "sessionClosed");
  assert.equal(closed.callId, listed);
  assert.deepEqual(closed.input, { sessionId: "idle-session" });
  assert.equal(listCalls, 1, "revocation must reach the host before runtime reads session state");
  h.send({
    protocol: BROWSER_SIDECAR_PROTOCOL_VERSION,
    op: "host.callback.result",
    id: closed.id,
    ok: true,
    result: null,
  });
  assert.deepEqual(await h.next(), { id: listed, ok: true, result: [] });
  assert.equal(listCalls, 2);
  assert.equal(await h.close(), 0);
});

test("EOF during approval rejects the action instead of hanging or granting", { timeout: 5_000 }, async () => {
  let approvalStarted = false;
  let approvalFinished = false;
  const h = harness({
    runtime: (callbacks) => ({
      async fill() {
        approvalStarted = true;
        await callbacks.requestApproval({
          action: "fill", level: 3, sessionId: "session-1", pageId: "page-1", origin: "https://example.com",
        });
        approvalFinished = true;
      },
    }),
    actions: [{ id: "page.fill", dispatch: (runtime) => runtime.fill() }],
  });
  h.execute("page.fill");
  const approval = await h.next();
  assert.equal(approval.kind, "approval");
  h.input.end();
  const reply = await h.next();
  assert.equal(reply.ok, false);
  assert.equal(reply.error.code, "internal_error");
  assert.equal(await h.close(), 1);
  assert.equal(approvalStarted, true);
  assert.equal(approvalFinished, false);
});

test("production typed errors replace sensitive runtime text with fixed safe messages", { timeout: 5_000 }, async () => {
  const { runBrowserSidecar: runBundledSidecar } = await import("../out/browser-sidecar.mjs");
  const input = new PassThrough();
  const output = new PassThrough();
  const lines = readline.createInterface({ input: output, crlfDelay: Infinity });
  const replies = lines[Symbol.asyncIterator]();
  const actions = [{
    id: "runtime.sensitiveFailure",
    dispatch() {
      const error = new Error("raw");
      error.name = "BrowserServiceError";
      error.code = "navigation_timeout";
      error.message = "Navigation failed at http://private-user:private-url-password@example.com/private?view=plain-query-secret; download save failed: \"/var/lib/coterm/private-profile/file.tmp\"; Authorization: Bearer private-bearer-secret";
      throw error;
    },
  }];
  const running = runBundledSidecar({ input, output, actions, runtimeFactory: () => ({}) });
  const id = randomUUID();
  input.write(`${JSON.stringify({ protocol: BROWSER_SIDECAR_PROTOCOL_VERSION, op: "execute", id, action: actions[0].id, input: {} })}\n`);
  const reply = JSON.parse((await replies.next()).value);
  assert.equal(reply.ok, false);
  assert.deepEqual(reply.error, {
    code: "navigation_timeout",
    message: "Browser navigation timed out.",
  });
  assert.ok(!reply.error.message.includes("private-user"));
  assert.ok(!reply.error.message.includes("private-url-password"));
  assert.ok(!reply.error.message.includes("plain-query-secret"));
  assert.ok(!reply.error.message.includes("private-bearer-secret"));
  assert.ok(!reply.error.message.includes("/var/lib/coterm"));
  input.end();
  assert.equal(await running, 0);
  lines.close();
});

test("production bundle import context loads Playwright without launching Chromium", () => {
  const result = spawnSync(
    process.execPath,
    [
      "--input-type=module",
      "--eval",
      "const { chromium } = await import('playwright'); if (!chromium) process.exit(2);",
    ],
    {
      cwd: new URL("../out/", import.meta.url),
      env: { PATH: process.env.PATH || "" },
      encoding: "utf8",
      timeout: 10_000,
    },
  );
  assert.equal(result.status, 0, result.stderr || result.error?.message);
});

test("default runtime preserves boolean denial and typed host approval timeout", { timeout: 5_000 }, async () => {
  const { createDefaultRuntime } = await import("../out/browser-sidecar.mjs");
  const previousUserData = process.env.COTERM_BROWSER_USER_DATA_DIR;
  const previousWorkspace = process.env.COTERM_BROWSER_WORKSPACE_ROOT;
  const root = fileURLToPath(new URL(`../target/browser-runtime-callback-tests/${randomUUID()}/`, import.meta.url));
  process.env.COTERM_BROWSER_USER_DATA_DIR = root;
  process.env.COTERM_BROWSER_WORKSPACE_ROOT = root;
  const managed = {
    info: { sessionId: "session-1", id: "page-1" },
    page: { url: () => "https://example.com/path" },
  };
  const withRuntime = async (requestApproval, expectedCode) => {
    const runtime = await createDefaultRuntime({ requestApproval });
    try {
      await assert.rejects(runtime.approve("fill", managed, 3), (error) => {
        assert.equal(error.code, expectedCode);
        return true;
      });
    } finally {
      await runtime.dispose();
    }
  };
  try {
    await withRuntime(async () => false, "approval_denied");
    await withRuntime(async () => {
      const error = new Error("host cancellation");
      error.name = "BrowserServiceError";
      error.code = "approval_timeout";
      throw error;
    }, "approval_timeout");
  } finally {
    if (previousUserData === undefined) delete process.env.COTERM_BROWSER_USER_DATA_DIR;
    else process.env.COTERM_BROWSER_USER_DATA_DIR = previousUserData;
    if (previousWorkspace === undefined) delete process.env.COTERM_BROWSER_WORKSPACE_ROOT;
    else process.env.COTERM_BROWSER_WORKSPACE_ROOT = previousWorkspace;
  }
});

test("default runtime bridges the artifact store and preview to typed host callbacks without owning close", { timeout: 5_000 }, async () => {
  const calls = [];
  const document = {
    source: { finalUrl: "https://example.com/page", title: "Example" },
    text: "native artifact text", links: [],
  };
  await withDefaultRuntime({
    artifactSave: async (input) => {
      calls.push({ kind: "artifactSave", input });
      return "/native/browser-cache/example.com/page.md";
    },
    artifactScreenshot: async (input) => {
      calls.push({ kind: "artifactScreenshot", input });
      return "/native/browser-cache/example.com/shot.png";
    },
    artifactAddDocument: async (input) => {
      calls.push({ kind: "artifactAddDocument", input });
      return null;
    },
    artifactSearch: async (input) => {
      calls.push({ kind: "artifactSearch", input });
      return [{ path: "/native/doc.md", snippet: "native artifact" }];
    },
    artifactRelated: async (input) => {
      calls.push({ kind: "artifactRelated", input });
      return [{ url: "https://example.com/related", direction: "out" }];
    },
    previewLocalFile: async (input) => {
      calls.push({ kind: "previewLocalFile", input });
      return { url: "http://127.0.0.1:18765/artifact-preview/native/page.html" };
    },
  }, "18765", async (runtime) => {
    const saveInput = { projectId: "project-1", document, format: "markdown" };
    assert.equal(await runtime.artifacts.save(saveInput), "/native/browser-cache/example.com/page.md");
    assert.equal(await runtime.artifacts.saveScreenshot({
      data: Buffer.from("native-image"), pageUrl: document.source.finalUrl, title: "Example", extension: "png",
    }), "/native/browser-cache/example.com/shot.png");
    assert.deepEqual(await runtime.searchBrowserIndex({ query: "artifact", projectId: "project-1" }), [
      { path: "/native/doc.md", snippet: "native artifact" },
    ]);
    const related = runtime.artifacts.related({ url: document.source.finalUrl, sameHostOnly: true });
    assert.ok(related instanceof Promise, "registry dispatch awaits the internally asynchronous related bridge");
    assert.deepEqual(await related, [{ url: "https://example.com/related", direction: "out" }]);
    const paths = { markdownPath: "/workspace/crawl/page.md", jsonPath: "/workspace/crawl/page.json" };
    await runtime.artifacts.addDocument("project-1", document, paths, "crawl-1");
    assert.deepEqual(await runtime.previewLocalFile({ path: "/workspace/page.html" }), {
      url: "http://127.0.0.1:18765/artifact-preview/native/page.html",
    });
    assert.ok(runtime.networkPolicy.allowHosts.has("127.0.0.1:18765"));
    assert.ok(runtime.networkPolicy.allowHosts.has("localhost:18765"));
    runtime.artifacts.close();
    await runtime.dispose();
    assert.equal(await runtime.artifacts.save(saveInput), "/native/browser-cache/example.com/page.md", "bridge close leaves the native store available to its owner");
    assert.deepEqual(calls.at(-2), { kind: "previewLocalFile", input: { path: "/workspace/page.html" } });
    const addedDocument = calls.find((call) => call.kind === "artifactAddDocument");
    assert.deepEqual(addedDocument.input, {
      projectId: "project-1", document, paths, crawlId: "crawl-1",
    });
    const screenshot = calls.find((call) => call.kind === "artifactScreenshot");
    assert.equal(screenshot.input.data, Buffer.from("native-image").toString("base64"));
    assert.equal(typeof screenshot.input.data, "string");
    assert.ok(!calls.some((call) => /close|process|fs|eval/i.test(call.kind)));
  });
});

test("ordinary screenshots emit saved events while artifact-only and element shots only save artifacts", { timeout: 5_000 }, async () => {
  const screenshots = [];
  const events = [];
  await withDefaultRuntime({
    artifactScreenshot: async (input) => {
      const path = `/native/shot-${screenshots.length}.${input.extension}`;
      screenshots.push({ input, path });
      return path;
    },
    artifactSaved: async (metadata) => {
      events.push(metadata);
      return null;
    },
  }, "18765", async (runtime) => {
    const locator = {
      count: async () => 1,
      boundingBox: async () => ({ width: 20, height: 20 }),
      screenshot: async () => Buffer.from("element"),
    };
    const page = {
      url: () => "https://example.com/page",
      viewportSize: () => ({ width: 100, height: 100 }),
      screenshot: async () => Buffer.from("ordinary"),
      mainFrame: () => ({ locator: () => locator }),
    };
    runtime.sessions.set("session-1", {
      lastActivityAt: Date.now(),
      pages: new Map([["page-1", { info: { id: "page-1", sessionId: "session-1", title: "Example" }, page }]]),
    });
    assert.equal(await runtime.screenshot("page-1"), `data:image/png;base64,${Buffer.from("ordinary").toString("base64")}`);
    assert.equal(events.length, 1);
    assert.deepEqual(events[0], {
      path: screenshots[0].path,
      pageUrl: "https://example.com/page",
      title: "Example",
      savedAt: events[0].savedAt,
    });
    assert.ok(Number.isFinite(Date.parse(events[0].savedAt)));
    assert.deepEqual(await runtime.screenshot("page-1", { artifactOnly: true }), {
      artifactPath: screenshots[1].path, bytes: Buffer.byteLength("ordinary"),
    });
    assert.deepEqual(await runtime.elementScreenshot({
      pageId: "page-1", target: { strategy: "css", selector: "#target" }, format: "png",
    }), { artifactPath: screenshots[2].path, bytes: Buffer.byteLength("element") });
    assert.equal(screenshots.length, 3);
    assert.equal(events.length, 1, "only the ordinary inline page screenshot emits artifactSaved");
  });
});

test("new-session grants have a typed callback and immediately update session DTO state", { timeout: 5_000 }, async () => {
  const sessionId = randomUUID();
  const h = harness({
    runtime: (callbacks) => ({
      createSession() {
        // BrowserRuntimeManager does not await this host callback and computes
        // the DTO before it settles. The sidecar finalizes it after the drain.
        void callbacks.grantNewSession(sessionId);
        assert.equal(callbacks.isSessionApprovalGranted(sessionId), false);
        return { id: sessionId, approvalGranted: callbacks.isSessionApprovalGranted(sessionId) };
      },
    }),
    actions: [{ id: "session.create", dispatch: (runtime) => runtime.createSession({}) }],
  });
  const execute = h.execute("session.create");
  const grant = await h.next();
  assert.equal(grant.op, "host.callback");
  assert.equal(grant.kind, "sessionAutoGrant");
  assert.equal(grant.callId, execute);
  assert.deepEqual(grant.input, { sessionId });
  h.send({ protocol: BROWSER_SIDECAR_PROTOCOL_VERSION, op: "host.callback.result", id: grant.id, ok: true, result: null });
  assert.deepEqual(await h.next(), {
    id: execute, ok: true, result: { id: sessionId, approvalGranted: true },
  });
  assert.equal(await h.close(), 0);
  assert.ok(!h.transcript().includes("newSessionAutoGrant"));
});

test("a rejected new-session grant cannot leak approval into later actions", { timeout: 5_000 }, async () => {
  const sessionId = randomUUID();
  const h = harness({
    actions: [listAction, { id: "session.create", dispatch: (runtime) => runtime.createSession() }],
    runtime: (callbacks) => ({
      createSession() {
        void callbacks.grantNewSession(sessionId);
        return { id: sessionId, approvalGranted: false };
      },
      listSessions() {
        return [{ id: sessionId, approvalGranted: callbacks.isSessionApprovalGranted(sessionId) }];
      },
    }),
  });
  const execute = h.execute("session.create");
  const grant = await h.next();
  assert.equal(grant.kind, "sessionAutoGrant");
  h.send({
    protocol: BROWSER_SIDECAR_PROTOCOL_VERSION, op: "host.callback.result", id: grant.id, ok: false,
    error: { code: "policy_denied", message: "denied" },
  });
  assert.deepEqual(await h.next(), {
    id: execute,
    ok: false,
    error: { code: "policy_denied", message: "Browser action was denied by policy." },
  });
  const listed = h.execute("session.list");
  assert.deepEqual(await h.next(), {
    id: listed,
    ok: true,
    result: [{ id: sessionId, approvalGranted: false }],
  });
  assert.equal(await h.close(), 0);
});

test("default runtime applies live host popout placement and full-access hooks", { timeout: 5_000 }, async () => {
  let policy = {
    allowPrivateNetwork: false,
    allowHosts: new Set(["localhost:18765"]),
    loopbackPort: 18765,
    popoutWindow: true,
    newSessionAutoGrant: true,
    windowPlacement: { x: 1920, y: 0, width: 1920, height: 1042 },
  };
  const grants = [];
  await withDefaultRuntime({
    runtimePolicy: async () => policy,
    grantNewSession: async (sessionId) => { grants.push(sessionId); },
  }, "18765", async (runtime) => {
    assert.equal(runtime.options.popoutWindowProvider(), false);
    await runtime.refreshPolicy();
    assert.equal(runtime.options.popoutWindowProvider(), true);
    assert.equal(runtime.options.newSessionAutoGrantProvider(), true);
    assert.deepEqual(runtime.options.windowPlacementProvider(), policy.windowPlacement);
    const sessionId = randomUUID();
    await runtime.options.grantSession(sessionId);
    assert.deepEqual(grants, [sessionId]);

    policy = { ...policy, popoutWindow: false, newSessionAutoGrant: false, windowPlacement: null };
    await runtime.refreshPolicy();
    assert.equal(runtime.options.popoutWindowProvider(), false);
    assert.equal(runtime.options.newSessionAutoGrantProvider(), false);
    assert.equal(runtime.options.windowPlacementProvider(), null);
  });
});

test("bundled sidecar refreshes the narrow runtime policy before every action", { timeout: 5_000 }, async () => {
  const { runBrowserSidecar: runBundledSidecar } = await import("../out/browser-sidecar.mjs");
  const input = new PassThrough();
  const output = new PassThrough();
  const lines = readline.createInterface({ input: output, crlfDelay: Infinity });
  const replies = lines[Symbol.asyncIterator]();
  const observed = [];
  const running = runBundledSidecar({
    input,
    output,
    runtimeFactory: (callbacks) => ({
      async refreshPolicy() {
        observed.push(await callbacks.runtimePolicy());
      },
      listSessions: () => observed,
      dispose: () => {},
    }),
  });
  for (const [index, allowPrivateNetwork] of [false, true].entries()) {
    const id = randomUUID();
    input.write(`${JSON.stringify({
      protocol: BROWSER_SIDECAR_PROTOCOL_VERSION, op: "execute", id,
      action: "session.list", input: {},
    })}\n`);
    const callback = JSON.parse((await replies.next()).value);
    assert.equal(callback.callId, id);
    assert.equal(callback.kind, "runtimePolicy");
    assert.deepEqual(callback.input, {});
    const loopbackPort = 18_090 + index;
    input.write(`${JSON.stringify({
      protocol: BROWSER_SIDECAR_PROTOCOL_VERSION, op: "host.callback.result",
      id: callback.id, ok: true,
      result: {
        allowPrivateNetwork, allowHosts: [`localhost:${loopbackPort}`], loopbackPort,
        popoutWindow: index === 1, newSessionAutoGrant: index === 1,
        windowPlacement: index === 1 ? { x: 1920, y: 0, width: 1920, height: 1042 } : null,
      },
    })}\n`);
    const reply = JSON.parse((await replies.next()).value);
    assert.equal(reply.id, id);
    assert.equal(reply.ok, true, JSON.stringify(reply.error));
  }
  assert.deepEqual(observed, [
    {
      allowPrivateNetwork: false, allowHosts: ["localhost:18090"], loopbackPort: 18_090,
      popoutWindow: false, newSessionAutoGrant: false, windowPlacement: null,
    },
    {
      allowPrivateNetwork: true, allowHosts: ["localhost:18091"], loopbackPort: 18_091,
      popoutWindow: true, newSessionAutoGrant: true,
      windowPlacement: { x: 1920, y: 0, width: 1920, height: 1042 },
    },
  ]);
  input.end();
  assert.equal(await running, 0);
  lines.close();
});

test("bundled production registry resolves all 40 direct actions and keeps batch in Rust", { timeout: 5_000 }, async () => {
  const { runBrowserSidecar: runBundledSidecar } = await import("../out/browser-sidecar.mjs");
  const input = new PassThrough();
  const output = new PassThrough();
  const lines = readline.createInterface({ input: output, crlfDelay: Infinity });
  const replies = lines[Symbol.asyncIterator]();
  const calls = [];
  const runtime = new Proxy(
    {
      artifacts: {
        related: (value) => {
          calls.push({ method: "artifacts.related", args: [value] });
          return { method: "artifacts.related", args: [value] };
        },
      },
      dispose: () => {},
      refreshPolicy: undefined,
      then: undefined,
    },
    {
      get(target, property) {
        if (property in target) return target[property];
        return (...args) => {
          calls.push({ method: property, args });
          return { method: property, args };
        };
      },
    },
  );
  const running = runBundledSidecar({ input, output, runtimeFactory: () => runtime });
  const actionIds = [
    "session.create", "session.list", "session.close", "page.new", "page.list", "page.close",
    "page.select", "page.navigate", "page.back", "page.forward", "page.reload", "page.stop",
    "page.snapshot", "page.screenshot", "page.click", "page.clickCoordinates", "page.fill",
    "page.type", "page.press", "page.waitFor", "page.scroll", "page.scrollIntoView", "page.hover",
    "page.snapshotDiff", "page.networkLog", "page.fetchToMarkdown", "page.elementScreenshot",
    "page.consoleLog", "page.assert", "page.dialog", "page.download", "page.batchFill", "page.upload",
    "page.extract", "page.evaluate", "page.saveExtraction", "artifact.searchIndex", "artifact.related",
    "page.previewLocalFile", "web.search",
  ];
  const expectedMethods = [
    "createSession", "listSessions", "closeSession", "newPage", "listPages", "closePage",
    "selectPage", "navigate", "goBack", "goForward", "reload", "stop", "snapshotPage", "screenshot",
    "click", "clickCoordinates", "fill", "type", "press", "waitFor", "scroll", "scrollIntoView",
    "hover", "snapshotDiff", "networkLog", "fetchToMarkdown", "elementScreenshot", "consoleLog",
    "assert", "respondDialog", "downloadNext", "batchFill", "setInputFiles", "extractPage",
    "evaluate", "saveExtraction", "searchBrowserIndex", "artifacts.related", "previewLocalFile",
    "searchWeb",
  ];
  for (const [index, action] of actionIds.entries()) {
    const id = randomUUID();
    input.write(`${JSON.stringify({ protocol: BROWSER_SIDECAR_PROTOCOL_VERSION, op: "execute", id, action, input: {} })}\n`);
    const reply = await replies.next();
    assert.equal(reply.done, false);
    const parsed = JSON.parse(reply.value);
    assert.equal(parsed.id, id, action);
    assert.equal(parsed.ok, true, `${action}: ${JSON.stringify(parsed.error)}`);
    assert.equal(calls.at(-1).method, expectedMethods[index], action);
  }
  const batch = randomUUID();
  input.write(`${JSON.stringify({ protocol: BROWSER_SIDECAR_PROTOCOL_VERSION, op: "execute", id: batch, action: "page.batch", input: {} })}\n`);
  const batchReply = JSON.parse((await replies.next()).value);
  assert.equal(batchReply.ok, false);
  assert.equal(batchReply.error.code, "invalid_input");
  assert.equal(calls.length, 40);
  assert.ok(calls.some((call) => call.method === "createSession"));
  assert.ok(calls.some((call) => call.method === "searchWeb"));
  input.end();
  assert.equal(await running, 0);
  lines.close();
});
