import { randomUUID } from "node:crypto";
import { once } from "node:events";
import { isAbsolute } from "node:path";
import { pathToFileURL } from "node:url";

export const BROWSER_SIDECAR_PROTOCOL_VERSION = 2;
export const BROWSER_SIDECAR_LINE_LIMIT = 1_000_000;
const BROWSER_SIDECAR_ARTIFACT_CALLBACK_LINE_LIMIT = 16_000_000;

const UUID_PATTERN = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const REQUEST_FIELDS = new Set(["protocol", "op", "id", "action", "input"]);
const ERROR_MESSAGES = {
  invalid_input: "Browser action input is invalid.",
  session_not_ready: "Browser session is not ready.",
  approval_denied: "Browser action approval was denied.",
  approval_timeout: "Browser action approval timed out.",
  secret_unavailable: "Browser secret is unavailable.",
  timeout: "Browser action timed out.",
  internal_error: "Browser sidecar action failed.",
  not_found: "Browser target was not found.",
  ambiguous: "Browser target is ambiguous.",
  detached: "Browser target is detached.",
  not_visible: "Browser target is not visible.",
  not_enabled: "Browser runtime is not enabled.",
  covered: "Browser target is covered.",
  navigation_timeout: "Browser navigation timed out.",
  download_blocked: "Browser download was blocked.",
  permission_denied: "Browser action permission was denied.",
  policy_denied: "Browser action was denied by policy.",
  stale_snapshot: "Browser snapshot is stale.",
  browser_crashed: "Browser sidecar action failed.",
  busy: "Browser runtime is busy.",
  captcha_wall: "Browser navigation encountered a captcha wall.",
  rate_limited: "Browser action rate limit was exceeded.",
};

/**
 * Persistent typed NDJSON adapter around the existing Playwright runtime.
 * The entry is bundled for production by scripts/build-browser-sidecar.mjs;
 * offline tests inject both the registry and runtime without importing it.
 *
 * Only validated internal action IDs cross this boundary. There is no module
 * import, process execution, or page-evaluate escape hatch in the transport.
 */
export async function runBrowserSidecar({
  input = process.stdin,
  output = process.stdout,
  runtimeFactory = createDefaultRuntime,
  actions,
} = {}) {
  let runtimePromise;
  let actionsPromise;
  let runtime;
  let exitCode = 0;
  let activeCallId = null;
  let inputClosed = false;
  let writeChain = Promise.resolve();
  const executions = createExecutionQueue(32);
  const pendingCallbacks = new Map();
  const backgroundCallbacks = new Set();
  const deferredSessionClosures = new Set();
  const sessionGrants = new Map();

  const getActions = () => {
    actionsPromise ??= actions ? Promise.resolve(actions) : loadDefaultActions();
    return actionsPromise;
  };
  const getRuntime = () => {
    runtimePromise ??= Promise.resolve()
      .then(() => runtimeFactory(hostCallbacks))
      .then((created) => {
        runtime = created;
        return created;
      });
    return runtimePromise;
  };
  const emitReply = (reply) => {
    writeChain = writeChain.then(() => writeReply(output, reply));
    return writeChain;
  };
  const requestHostCallback = async (kind, input) => {
    if (inputClosed) throw protocolError("Browser callback cannot outlive sidecar input.");
    if (!activeCallId) throw protocolError("Browser callback has no active action.");
    const id = randomUUID();
    const callId = activeCallId;
    const response = new Promise((resolve, reject) => {
      pendingCallbacks.set(id, { kind, callId, resolve, reject });
    });
    try {
      await emitReply({ protocol: BROWSER_SIDECAR_PROTOCOL_VERSION, op: "host.callback", id, callId, kind, input });
    } catch (error) {
      // This callback never reached the host, so EOF must not later reject an
      // otherwise orphaned response promise after the action already failed.
      pendingCallbacks.delete(id);
      throw error;
    }
    return response;
  };
  const trackBackground = (work) => {
    backgroundCallbacks.add(work);
    work.then(
      () => backgroundCallbacks.delete(work),
      () => backgroundCallbacks.delete(work),
    );
    return work;
  };
  const flushDeferredSessionClosures = async () => {
    const closures = [...deferredSessionClosures];
    deferredSessionClosures.clear();
    await Promise.all(closures.map((sessionId) => trackBackground(
      requestHostCallback("sessionClosed", { sessionId }),
    )));
  };
  const drainBackgroundCallbacks = async () => {
    while (backgroundCallbacks.size > 0) {
      await Promise.all([...backgroundCallbacks]);
    }
  };
  const hostCallbacks = {
    async requestApproval(request) {
      const outcome = await requestHostCallback("approval", request);
      sessionGrants.set(request.sessionId, outcome.sessionGranted);
      return outcome.approved;
    },
    runtimePolicy: () => requestHostCallback("runtimePolicy", {}),
    grantNewSession(sessionId) {
      // The original manager invokes this after createSession succeeds but does
      // not await its return. Grant locally only after the host accepts: an
      // error must never leave a live session able to bypass later approvals.
      return trackBackground((async () => {
        await requestHostCallback("sessionAutoGrant", { sessionId });
        sessionGrants.set(sessionId, true);
      })());
    },
    resolveSecret: (secretRef) => requestHostCallback("secretResolve", { secretRef }),
    consumeSecret: (secretRef) => requestHostCallback("secretConsume", { secretRef }),
    artifactSave: (input) => requestHostCallback("artifactSave", input),
    artifactAddDocument: (input) => requestHostCallback("artifactAddDocument", input),
    artifactScreenshot: (input) => requestHostCallback("artifactScreenshot", input),
    artifactSearch: (input) => requestHostCallback("artifactSearch", input),
    artifactRelated: (input) => requestHostCallback("artifactRelated", input),
    artifactSaved: (metadata) => trackBackground(requestHostCallback("artifactSaved", metadata)),
    previewLocalFile: (input) => requestHostCallback("previewLocalFile", input),
    isSessionApprovalGranted: (sessionId) => sessionGrants.get(sessionId) === true,
    onSessionClosed(sessionId) {
      sessionGrants.delete(sessionId);
      // The original constructor callback is synchronous. Idle reclamation may
      // happen between actions, so queue that revocation ahead of the next
      // action. Explicit close notifications are drained before its result.
      if (!activeCallId) {
        deferredSessionClosures.add(sessionId);
        return;
      }
      trackBackground(requestHostCallback("sessionClosed", { sessionId }));
    },
  };

  const reading = (async () => {
    let failed = false;
    try {
      for await (const line of ndjsonLines(input)) {
        let request;
        try {
          request = JSON.parse(line);
        } catch {
          throw protocolError("Invalid browser sidecar JSON.");
        }
        if (request?.op === "host.callback.result") {
          settleCallbackResult(request, pendingCallbacks);
          continue;
        }
        const id = typeof request?.id === "string" && UUID_PATTERN.test(request.id) ? request.id : null;
        if (!id || !validRequest(request)) {
          if (!id) throw protocolError("Invalid browser sidecar request ID.");
          await emitReply({
            id,
            ok: false,
            error: { code: "invalid_input", message: "Invalid browser sidecar request." },
          });
          continue;
        }
        executions.push(request);
      }
    } catch {
      failed = true;
      exitCode = 1;
    } finally {
      inputClosed = true;
      executions.close(failed);
      if (pendingCallbacks.size > 0) exitCode = 1;
      for (const pending of pendingCallbacks.values()) {
        pending.reject(protocolError("Browser sidecar input closed during a host callback."));
      }
      pendingCallbacks.clear();
    }
  })();

  try {
    while (true) {
      const request = await executions.next();
      if (request === null) break;
      const id = request.id;
      const registry = new Map((await getActions()).map((definition) => [definition.id, definition]));
      const definition = registry.get(request.action);
      if (!definition) {
        await emitReply({ id, ok: false, error: { code: "invalid_input", message: "Unsupported browser action." } });
        continue;
      }
      if (definition.composite) {
        await emitReply({
          id,
          ok: false,
          error: { code: "invalid_input", message: "Composite browser actions stay in the native dispatcher." },
        });
        continue;
      }

      activeCallId = id;
      try {
        await flushDeferredSessionClosures();
        const activeRuntime = await getRuntime();
        if (typeof activeRuntime.refreshPolicy === "function") await activeRuntime.refreshPolicy();
        let result = await definition.dispatch(activeRuntime, request.input);
        await drainBackgroundCallbacks();
        // BrowserRuntimeManager returns before its non-awaited grant callback
        // settles. Restore the original DTO's post-grant state only after the
        // host callback succeeded; rejected grants retain false and no map entry.
        if (definition.id === "session.create" && result?.approvalGranted === false && sessionGrants.get(result.id) === true) {
          result = { ...result, approvalGranted: true };
        }
        activeCallId = null;
        await emitReply({ id, ok: true, result: result === undefined ? null : result });
      } catch (error) {
        activeCallId = null;
        await emitReply({ id, ok: false, error: normalizeError(error) });
      }
    }
    await reading;
  } catch {
    exitCode = 1;
    executions.close(true);
  } finally {
    for (const pending of pendingCallbacks.values()) pending.reject(protocolError("Browser sidecar stopped."));
    pendingCallbacks.clear();
    if (runtime && typeof runtime.dispose === "function") {
      try {
        await runtime.dispose();
      } catch {
        exitCode = 1;
      }
    }
    await Promise.allSettled([...backgroundCallbacks]);
    await reading;
  }
  return exitCode;
}

function createExecutionQueue(limit) {
  const items = [];
  const readers = [];
  let closed = false;
  return {
    push(item) {
      if (closed) return;
      const reader = readers.shift();
      if (reader) {
        reader(item);
        return;
      }
      // Never suspend the NDJSON reader for buffer space: it must remain able
      // to consume the callback reply that lets the active action finish.
      if (items.length >= limit) throw protocolError("Too many queued browser actions.");
      items.push(item);
    },
    next() {
      if (items.length > 0) return Promise.resolve(items.shift());
      if (closed) return Promise.resolve(null);
      return new Promise((resolve) => readers.push(resolve));
    },
    close(discard = false) {
      closed = true;
      if (discard) items.length = 0;
      for (const resolve of readers.splice(0)) resolve(null);
    },
  };
}

function settleCallbackResult(message, pendingCallbacks) {
  if (!message || typeof message !== "object" || Array.isArray(message)) {
    throw protocolError("Invalid browser callback response.");
  }
  const allowed = new Set(["protocol", "op", "id", "ok", "result", "error"]);
  if (
    Object.keys(message).some((key) => !allowed.has(key)) ||
    message.protocol !== BROWSER_SIDECAR_PROTOCOL_VERSION ||
    typeof message.id !== "string" ||
    !UUID_PATTERN.test(message.id) ||
    typeof message.ok !== "boolean"
  ) {
    throw protocolError("Invalid browser callback response.");
  }
  const pending = pendingCallbacks.get(message.id);
  if (!pending) throw protocolError("Unknown or duplicate browser callback response ID.");
  if (message.ok) {
    if (Object.hasOwn(message, "error")) throw protocolError("Ambiguous browser callback response.");
    if (pending.kind === "approval") {
      const result = message.result;
      if (
        !result || typeof result !== "object" || Array.isArray(result) ||
        Object.keys(result).length !== 2 ||
        typeof result.approved !== "boolean" || typeof result.sessionGranted !== "boolean"
      ) {
        throw protocolError("Invalid approval callback response.");
      }
    } else if (!validCallbackResult(pending.kind, message.result)) {
      throw protocolError(`Invalid ${pending.kind} callback response.`);
    }
    pendingCallbacks.delete(message.id);
    pending.resolve(message.result);
    return;
  }
  if (Object.hasOwn(message, "result") || !validCallbackError(message.error)) {
    throw protocolError("Invalid browser callback error.");
  }
  pendingCallbacks.delete(message.id);
  const error = new Error(ERROR_MESSAGES[message.error.code]);
  error.name = "BrowserServiceError";
  error.code = message.error.code;
  pending.reject(error);
}

function validCallbackResult(kind, result) {
  if (kind === "runtimePolicy") {
    return result && typeof result === "object" && !Array.isArray(result) &&
      Object.keys(result).length === 6 &&
      typeof result.allowPrivateNetwork === "boolean" &&
      Array.isArray(result.allowHosts) && result.allowHosts.length <= 256 &&
      result.allowHosts.every((host) => typeof host === "string" && host.length >= 1 && host.length <= 259) &&
      (result.loopbackPort === null || (Number.isInteger(result.loopbackPort) && result.loopbackPort >= 1 && result.loopbackPort <= 65_535)) &&
      typeof result.popoutWindow === "boolean" && typeof result.newSessionAutoGrant === "boolean" &&
      (result.windowPlacement === null || validWindowPlacement(result.windowPlacement));
  }
  if (kind === "sessionClosed" || kind === "sessionAutoGrant" || kind === "artifactSaved" || kind === "artifactAddDocument") return result === null;
  if (kind === "artifactSearch" || kind === "artifactRelated") return Array.isArray(result);
  if (kind === "previewLocalFile") {
    return result && typeof result === "object" && !Array.isArray(result) &&
      Object.keys(result).length === 1 && typeof result.url === "string" && result.url.length > 0 &&
      Buffer.byteLength(result.url, "utf8") <= BROWSER_SIDECAR_LINE_LIMIT;
  }
  if (["secretResolve", "secretConsume", "artifactSave", "artifactScreenshot"].includes(kind)) {
    return typeof result === "string" && (kind === "secretResolve" || kind === "secretConsume" || result.length > 0) &&
      Buffer.byteLength(result, "utf8") <= BROWSER_SIDECAR_LINE_LIMIT;
  }
  return false;
}

function validWindowPlacement(placement) {
  return placement && typeof placement === "object" && !Array.isArray(placement) &&
    Object.keys(placement).length === 4 &&
    [placement.x, placement.y].every((value) => Number.isSafeInteger(value) && Math.abs(value) <= 1_000_000) &&
    [placement.width, placement.height].every((value) => Number.isSafeInteger(value) && value >= 1 && value <= 1_000_000);
}

function validCallbackError(error) {
  return error && typeof error === "object" && !Array.isArray(error) &&
    Object.keys(error).length === 2 && Object.hasOwn(ERROR_MESSAGES, error.code) &&
    typeof error.message === "string" && error.message.length > 0 && error.message.length <= 8_192;
}

function protocolError(message) {
  const error = new Error(message);
  error.name = "BrowserServiceError";
  error.code = "internal_error";
  return error;
}

async function writeReply(output, reply) {
  const success = reply.ok === true;
  let serialized;
  try {
    serialized = JSON.stringify(reply);
  } catch {
    if (!success) throw new Error("Browser sidecar error serialization failed.");
    return writeReply(output, {
      id: reply.id,
      ok: false,
      error: { code: "internal_error", message: "Browser sidecar result could not be serialized." },
    });
  }
  const lineLimit = reply.op === "host.callback" &&
    (reply.kind === "artifactSave" || reply.kind === "artifactAddDocument" || reply.kind === "artifactScreenshot")
    ? BROWSER_SIDECAR_ARTIFACT_CALLBACK_LINE_LIMIT
    : BROWSER_SIDECAR_LINE_LIMIT;
  if (Buffer.byteLength(serialized, "utf8") > lineLimit) {
    if (!success) throw new Error("Browser sidecar error response exceeded the protocol limit.");
    return writeReply(output, {
      id: reply.id,
      ok: false,
      error: { code: "internal_error", message: "Browser sidecar result exceeds the protocol limit." },
    });
  }
  if (!output.write(`${serialized}\n`)) await once(output, "drain");
}

function validRequest(request) {
  return (
    request &&
    typeof request === "object" &&
    !Array.isArray(request) &&
    Object.keys(request).every((key) => REQUEST_FIELDS.has(key)) &&
    Object.keys(request).length === REQUEST_FIELDS.size &&
    request.protocol === BROWSER_SIDECAR_PROTOCOL_VERSION &&
    request.op === "execute" &&
    typeof request.action === "string" &&
    request.action.length > 0 &&
    request.input &&
    typeof request.input === "object" &&
    !Array.isArray(request.input)
  );
}

async function* ndjsonLines(input) {
  let pending = Buffer.alloc(0);
  for await (const chunk of input) {
    pending = Buffer.concat([pending, Buffer.from(chunk)]);
    let newline;
    while ((newline = pending.indexOf(10)) >= 0) {
      const line = pending.subarray(0, newline);
      pending = pending.subarray(newline + 1);
      if (line.length > BROWSER_SIDECAR_LINE_LIMIT) throw new Error("NDJSON line limit exceeded.");
      yield line.toString("utf8");
    }
    if (pending.length > BROWSER_SIDECAR_LINE_LIMIT) throw new Error("NDJSON line limit exceeded.");
  }
  if (pending.length > 0) yield pending.toString("utf8");
}

function normalizeError(error) {
  if (error?.name === "BrowserServiceError" && Object.hasOwn(ERROR_MESSAGES, error.code)) {
    // The original message may wrap Playwright URL/userinfo or host-path
    // errors. Preserve only the typed contract and bounded safe metadata across
    // this trust boundary.
    const normalized = { code: error.code, message: ERROR_MESSAGES[error.code] };
    if (error.code === "busy" && Number.isSafeInteger(error.retryAfterMs)
      && error.retryAfterMs >= 0 && error.retryAfterMs <= 300_000) {
      normalized.retryAfterMs = error.retryAfterMs;
    }
    if (error.code === "captcha_wall" && typeof error.host === "string"
      && error.host.length > 0 && error.host.length <= 259
      && /^[A-Za-z0-9.:[\]-]+$/.test(error.host)) {
      normalized.host = error.host;
      const allowed = new Set([
        "https://lite.duckduckgo.com/lite/?q=",
        "https://search.brave.com/search?q=",
      ]);
      if (Array.isArray(error.suggestion)) {
        normalized.suggestion = [...new Set(error.suggestion.filter((value) => allowed.has(value)))];
      }
    }
    return normalized;
  }
  if (error?.name === "ZodError") {
    return { code: "invalid_input", message: "Browser action input is invalid." };
  }
  const message = typeof error?.message === "string" ? error.message.toLowerCase() : "";
  if (message.includes("download is starting")) {
    return { code: "download_blocked", message: "The page started a download instead of navigating." };
  }
  if (message.includes("timeout")) {
    return { code: "navigation_timeout", message: "Browser navigation timed out." };
  }
  if (message.includes("not visible")) {
    return { code: "not_visible", message: "Browser target is not visible." };
  }
  if (message.includes("not enabled")) {
    return { code: "not_enabled", message: "Browser runtime is not enabled." };
  }
  if (message.includes("detached")) {
    return { code: "detached", message: "Browser target is detached." };
  }
  return { code: "browser_crashed", message: "Browser sidecar action failed." };
}

async function loadDefaultActions() {
  const { browserActionRegistry } = await import("../src/main/browser/browser-action-registry");
  return browserActionRegistry;
}

export async function createDefaultRuntime(hostCallbacks) {
  const userDataPath = process.env.COTERM_BROWSER_USER_DATA_DIR;
  if (!userDataPath || !isAbsolute(userDataPath)) {
    const error = new Error("Browser sidecar user data directory is unavailable.");
    error.name = "BrowserServiceError";
    error.code = "not_enabled";
    throw error;
  }
  const workspaceRoot = process.env.COTERM_BROWSER_WORKSPACE_ROOT || userDataPath;
  if (!isAbsolute(workspaceRoot)) {
    const error = new Error("Browser sidecar workspace root is unavailable.");
    error.name = "BrowserServiceError";
    error.code = "not_enabled";
    throw error;
  }
  const allowHosts = new Set(
    (process.env.COTERM_BROWSER_ALLOW_HOSTS || "")
      .split(",")
      .map((host) => host.trim())
      .filter(Boolean),
  );
  const [{ BrowserRuntimeManager }, { BrowserServiceError }] = await Promise.all([
    import("../src/main/browser/browser-runtime-manager"),
    import("../src/main/browser/browser-errors"),
  ]);
  const callRuntimeHook = async (operation) => {
    try {
      return await operation();
    } catch (error) {
      if (error?.name === "BrowserServiceError" && Object.hasOwn(ERROR_MESSAGES, error.code)) {
        throw new BrowserServiceError(error.code, ERROR_MESSAGES[error.code]);
      }
      throw error;
    }
  };
  const portText = process.env.COTERM_BROWSER_PORT;
  const parsedPort = portText && /^\d{1,5}$/.test(portText) ? Number(portText) : null;
  const loopbackPort = parsedPort !== null && parsedPort >= 1 && parsedPort <= 65_535 ? parsedPort : null;
  let currentPolicy = {
    allowPrivateNetwork: process.env.COTERM_BROWSER_ALLOW_PRIVATE === "1",
    allowHosts,
    loopbackPort,
    popoutWindow: false,
    newSessionAutoGrant: false,
    windowPlacement: null,
  };
  const manager = new BrowserRuntimeManager({
    userDataPath,
    workspaceRoot,
    allowPrivateNetwork: process.env.COTERM_BROWSER_ALLOW_PRIVATE === "1",
    allowHosts,
    policyProvider: () => currentPolicy,
    loopbackPort: () => currentPolicy.loopbackPort,
    previewRoots: () => [workspaceRoot, userDataPath],
    requestApproval: (request) => callRuntimeHook(() => hostCallbacks.requestApproval(request)),
    resolveSecret: (reference) => callRuntimeHook(() => hostCallbacks.resolveSecret(reference)),
    consumeSecret: (reference) => callRuntimeHook(() => hostCallbacks.consumeSecret(reference)),
    onScreenshotSaved: (metadata) => {
      void callRuntimeHook(() => hostCallbacks.artifactSaved(metadata)).catch(() => undefined);
    },
    isSessionApprovalGranted: hostCallbacks.isSessionApprovalGranted,
    onSessionClosed: hostCallbacks.onSessionClosed,
    // Only trusted host policy can enable these original post-create hooks.
    // Action input can neither place windows nor grant itself session access.
    popoutWindowProvider: () => currentPolicy.popoutWindow === true,
    windowPlacementProvider: () => currentPolicy.popoutWindow === true ? currentPolicy.windowPlacement : null,
    newSessionAutoGrantProvider: () => currentPolicy.newSessionAutoGrant === true,
    grantSession: (sessionId) => hostCallbacks.grantNewSession(sessionId),
  });

  // BrowserRuntimeManager's TypeScript `private` is not a runtime #field. Keep
  // its page/session implementation intact and replace only the narrow store
  // surface, so native Rust owns artifact/index paths and shutdown. The local
  // constructor-created store must not retain a second index handle.
  manager.artifacts.close();
  manager.artifacts = {
    save: (input) => callRuntimeHook(() => hostCallbacks.artifactSave(input)),
    saveScreenshot: ({ data, pageUrl, title, extension }) => callRuntimeHook(() => hostCallbacks.artifactScreenshot({
      data: data.toString("base64"), pageUrl, title, extension,
    })),
    search: (input) => callRuntimeHook(() => hostCallbacks.artifactSearch(input)),
    related: (input) => callRuntimeHook(() => hostCallbacks.artifactRelated(input)),
    addDocument: (projectId, document, paths, crawlId) => callRuntimeHook(async () => {
      await hostCallbacks.artifactAddDocument({
        projectId,
        document,
        ...(paths ? { paths } : {}),
        ...(crawlId ? { crawlId } : {}),
      });
    }),
    // Rust owns the native BrowserArtifactStore and closes it during host
    // shutdown; BrowserRuntimeManager.dispose() must not close it here.
    close() {},
  };
  manager.previewLocalFile = (input) => callRuntimeHook(() => hostCallbacks.previewLocalFile(input));
  manager.refreshPolicy = async () => {
    currentPolicy = await callRuntimeHook(() => hostCallbacks.runtimePolicy());
  };
  return manager;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  process.exitCode = await runBrowserSidecar();
}
