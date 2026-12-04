import assert from "node:assert/strict";
import { EventEmitter } from "node:events";
import { spawn } from "node:child_process";
import { resolve } from "node:path";
import { PassThrough, Writable } from "node:stream";
import { test } from "node:test";

import {
  createDefaultWorker,
  LIVE_VOICE_NDJSON_MAX_LINE_BYTES,
  LIVEKIT_WORKER_ENV,
  runLiveVoiceSidecar,
} from "./live-voice-sidecar.mjs";

const baseEnv = Object.freeze({
  COTERM_LIVE_VOICE_NDJSON_VERSION: "1",
  COTERM_LIVEKIT_URL: "ws://127.0.0.1:7880",
  COTERM_LIVEKIT_API_KEY: "host-api-key",
  COTERM_LIVEKIT_API_SECRET: "host-api-secret-that-must-not-be-echoed",
  COTERM_LIVEKIT_ROOM: "voice-room",
  COTERM_LIVEKIT_VOICE_SESSION_ID: "voice-session",
  COTERM_LIVEKIT_STT_URL: "http://127.0.0.1:8766/transcribe",
});

function harness(options = {}) {
  const input = new PassThrough();
  let text = "";
  const output = new Writable({
    write(chunk, _encoding, callback) {
      text += chunk.toString("utf8");
      setTimeout(callback, options.writeDelayMs ?? 0);
    },
  });
  let errors = "";
  const errorOutput = new Writable({
    write(chunk, _encoding, callback) {
      errors += chunk.toString("utf8");
      callback();
    },
  });
  const seen = [];
  const engine = {
    async start() {
      seen.push(["start"]);
      options.onStart?.();
    },
    speak(value) {
      seen.push(["speak", value]);
    },
    stopSpeaking() {
      seen.push(["stop"]);
    },
    async dispose() {
      seen.push(["dispose"]);
    },
  };
  let sideEffects = 0;
  const running = runLiveVoiceSidecar({
    input,
    output,
    errorOutput,
    env: options.env ?? baseEnv,
    signalTarget: options.signalTarget ?? new EventEmitter(),
    createWorker: options.createWorker ?? (async (_env, emit) => ({
      engine,
      shutdownSideEffects: async () => {
        sideEffects += 1;
      },
    })),
  });
  return {
    input,
    output,
    running,
    engine,
    seen,
    events: () => text.split("\n").filter(Boolean).map((line) => JSON.parse(line)),
    rawOutput: () => text,
    errors: () => errors,
    sideEffects: () => sideEffects,
  };
}

const tick = () => new Promise((resolve) => setImmediate(resolve));

test("forwards pre-ready events and all six typed events in order across backpressure", async () => {
  const h = harness({
    writeDelayMs: 2,
    createWorker: async (_env, emit) => {
      emit({ type: "stage", voiceSessionId: "voice-session", stage: "stt", state: "listening", atMs: 1 });
      return {
        engine: {
          async start() {
            emit({ type: "user-speech-started", voiceSessionId: "voice-session", atMs: 2 });
            emit({ type: "final-utterance", voiceSessionId: "voice-session", text: " 使用者說話 ", detectedLanguage: "zh", atMs: 3 });
            emit({ type: "model-utterance", voiceSessionId: "voice-session", text: " 模型回答 ", atMs: 4 });
            emit({ type: "transport", voiceSessionId: "voice-session", state: "connected", atMs: 5 });
            emit({ type: "health", state: "ready", atMs: 6 });
          },
          speak() {},
          stopSpeaking() {},
          async dispose() {},
        },
        shutdownSideEffects: async () => undefined,
      };
    },
  });
  await tick();
  h.input.end('{"type":"shutdown"}\n');
  assert.equal(await h.running, 0);
  assert.deepEqual(h.events().map((event) => event.type), [
    "stage",
    "user-speech-started",
    "final-utterance",
    "model-utterance",
    "transport",
    "health",
  ]);
  assert.equal(h.events()[2].text, "使用者說話");
});

test("drops malformed, invalid UTF-8, raw-audio and oversized lines without losing the next valid command", async () => {
  const h = harness();
  await tick();
  h.input.write("{not-json}\n");
  h.input.write(Buffer.from([0xff, 0x0a]));
  h.input.write(`${JSON.stringify({ type: "speak", voiceSessionId: "voice-session", text: "blocked", audioBase64: "no" })}\n`);
  const oversized = `{"type":"speak","voiceSessionId":"voice-session","text":"${"x".repeat(LIVE_VOICE_NDJSON_MAX_LINE_BYTES + 100)}"}\n`;
  const midpoint = LIVE_VOICE_NDJSON_MAX_LINE_BYTES + 64;
  h.input.write(oversized.slice(0, midpoint));
  h.input.write(`${oversized.slice(midpoint)}{"type":"speak","voiceSessionId":"voice-session","text":" 保留中😀文 "}\n`);
  h.input.end('{"type":"stop-speaking"}\n{"type":"shutdown"}\n{"type":"shutdown"}\n');
  assert.equal(await h.running, 0);
  assert.deepEqual(h.seen, [["start"], ["speak", "保留中😀文"], ["stop"], ["dispose"]]);
  assert.equal(h.sideEffects(), 1);
});

test("EOF disposes the engine and does not emit a synthetic crash event", async () => {
  const h = harness();
  await tick();
  h.input.end();
  assert.equal(await h.running, 0);
  assert.deepEqual(h.seen, [["start"], ["dispose"]]);
  assert.deepEqual(h.events(), []);
});

test("signals use the same one-shot graceful shutdown path", async () => {
  const signalTarget = new EventEmitter();
  const h = harness({ signalTarget });
  await tick();
  signalTarget.emit("SIGTERM");
  signalTarget.emit("SIGINT");
  assert.equal(await h.running, 0);
  assert.deepEqual(h.seen, [["start"], ["dispose"]]);
  assert.equal(h.sideEffects(), 1);
});

test("shutdown finishes even when engine start is stalled and disposal throws", async () => {
  let disposed = 0;
  let sideEffects = 0;
  const h = harness({
    createWorker: async () => ({
      engine: {
        start() {
          return new Promise(() => undefined);
        },
        speak() {},
        stopSpeaking() {},
        dispose() {
          disposed += 1;
          throw new Error("synchronous native close failure");
        },
      },
      shutdownSideEffects() {
        sideEffects += 1;
        throw new Error("synchronous side-effect close failure");
      },
    }),
  });
  await tick();
  h.input.end('{"type":"shutdown"}\n');
  let deadline;
  const outcome = await Promise.race([
    h.running,
    new Promise((_, reject) => {
      deadline = setTimeout(() => reject(new Error("shutdown deadline exceeded")), 1_000);
    }),
  ]);
  clearTimeout(deadline);
  assert.equal(outcome, 0);
  assert.equal(disposed, 1);
  assert.equal(sideEffects, 1);
});

test("worker-start failure disposes resources and emits bounded degraded health without raw commands", async () => {
  const h = harness({
    createWorker: async () => ({
      engine: {
        async start() {
          throw new Error("synthetic start failure");
        },
        speak() {},
        stopSpeaking() {},
        async dispose() {
          h?.seen.push(["dispose"]);
        },
      },
      shutdownSideEffects: async () => undefined,
    }),
  });
  h.input.end('{"type":"speak","voiceSessionId":"voice-session","text":"must-not-leak"}\n');
  assert.equal(await h.running, 1);
  assert.deepEqual(h.events(), [{ type: "health", state: "degraded", atMs: h.events()[0].atMs, reasonCode: "worker-start-failed" }]);
  assert.match(h.events()[0].atMs.toString(), /^\d+$/);
  assert.match(h.errors(), /synthetic start failure/);
  assert.doesNotMatch(h.rawOutput(), /must-not-leak/);
  assert.equal(h.seen.some(([name]) => name === "dispose"), true);
});

test("rejects a missing or wrong transport version before loading an engine", async () => {
  let loaded = false;
  for (const version of [undefined, "2"]) {
    const env = { ...baseEnv, COTERM_LIVE_VOICE_NDJSON_VERSION: version };
    const h = harness({
      env,
      createWorker: async () => {
        loaded = true;
        throw new Error("must not load");
      },
    });
    h.input.end();
    assert.equal(await h.running, 1);
    assert.equal(h.events()[0].reasonCode, "worker-start-failed");
  }
  assert.equal(loaded, false);
});

test("cascade factory passes exact config and defaults without loading Gemini", async () => {
  let config;
  let emit;
  let geminiLoaded = false;
  let cleaned = 0;
  class FakeDuplex {
    constructor(value, deps) {
      config = value;
      emit = deps.emit;
    }
  }
  const worker = await createDefaultWorker(baseEnv, () => undefined, {
    loadDuplex: async () => ({
      DuplexEngine: FakeDuplex,
      shutdownWorkerSideEffects: async () => {
        cleaned += 1;
      },
    }),
    loadGemini: async () => {
      geminiLoaded = true;
      throw new Error("unexpected");
    },
  });
  assert.equal(geminiLoaded, false);
  assert.deepEqual(config, {
    url: baseEnv.COTERM_LIVEKIT_URL,
    apiKey: baseEnv.COTERM_LIVEKIT_API_KEY,
    apiSecret: baseEnv.COTERM_LIVEKIT_API_SECRET,
    room: baseEnv.COTERM_LIVEKIT_ROOM,
    voiceSessionId: baseEnv.COTERM_LIVEKIT_VOICE_SESSION_ID,
    sttUrl: baseEnv.COTERM_LIVEKIT_STT_URL,
    sttModel: "whisper-1",
    sttApiKey: "",
    ttsVoice: "zh-TW-HsiaoChenNeural",
  });
  assert.equal(typeof emit, "function");
  assert.equal(worker.engine instanceof FakeDuplex, true);
  await worker.shutdownSideEffects();
  assert.equal(cleaned, 1);
});

test("Gemini factory preserves provider overrides and the original shared side-effect cleanup", async () => {
  let config;
  let cleaned = 0;
  class FakeGemini {
    constructor(value) {
      config = value;
    }
  }
  class UnexpectedDuplex {
    constructor() {
      throw new Error("must not construct");
    }
  }
  const env = {
    ...baseEnv,
    [LIVEKIT_WORKER_ENV.provider]: "gemini",
    [LIVEKIT_WORKER_ENV.geminiApiKey]: "gemini-key",
    [LIVEKIT_WORKER_ENV.geminiModel]: "custom-live-model",
    [LIVEKIT_WORKER_ENV.geminiLanguage]: "en-US",
  };
  const worker = await createDefaultWorker(env, () => undefined, {
    loadGemini: async () => ({ GeminiLiveEngine: FakeGemini }),
    loadDuplex: async () => ({
      DuplexEngine: UnexpectedDuplex,
      shutdownWorkerSideEffects: async () => {
        cleaned += 1;
      },
    }),
  });
  assert.deepEqual(config, {
    url: env.COTERM_LIVEKIT_URL,
    apiKey: env.COTERM_LIVEKIT_API_KEY,
    apiSecret: env.COTERM_LIVEKIT_API_SECRET,
    room: env.COTERM_LIVEKIT_ROOM,
    voiceSessionId: env.COTERM_LIVEKIT_VOICE_SESSION_ID,
    geminiApiKey: "gemini-key",
    geminiModel: "custom-live-model",
    responseLanguage: "en-US",
  });
  assert.equal(worker.engine instanceof FakeGemini, true);
  await worker.shutdownSideEffects();
  assert.equal(cleaned, 1);
});

test("production bundle loads the real native engine and fails closed before networking when required STT config is absent", { timeout: 15_000 }, async (t) => {
  const env = { ...process.env };
  for (const name of Object.values(LIVEKIT_WORKER_ENV)) delete env[name];
  Object.assign(env, baseEnv);
  delete env.COTERM_LIVEKIT_STT_URL;
  const child = spawn(process.execPath, [resolve("out/live-voice-sidecar.mjs")], {
    env,
    stdio: ["pipe", "pipe", "pipe"],
  });
  t.after(() => {
    if (child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
  });
  let stdout = "";
  let stderr = "";
  child.stdout.setEncoding("utf8");
  child.stderr.setEncoding("utf8");
  child.stdout.on("data", (chunk) => { stdout += chunk; });
  child.stderr.on("data", (chunk) => { stderr += chunk; });
  const exited = new Promise((resolveExit, rejectExit) => {
    child.once("error", rejectExit);
    child.once("exit", (code, signal) => resolveExit({ code, signal }));
  });
  child.stdin.end();
  assert.deepEqual(await exited, { code: 1, signal: null });
  const events = stdout.split("\n").filter(Boolean).map((line) => JSON.parse(line));
  assert.equal(events.length, 1);
  assert.equal(events[0].type, "health");
  assert.equal(events[0].state, "degraded");
  assert.equal(events[0].reasonCode, "worker-start-failed");
  assert.match(stderr, /COTERM_LIVEKIT_STT_URL/);
  assert.doesNotMatch(`${stdout}${stderr}`, /host-api-secret/);
});

test("optional native engine import failures become degraded health and still honor NDJSON", async () => {
  const h = harness({
    createWorker: (env, emit) => createDefaultWorker(env, emit, {
      loadDuplex: async () => {
        throw new Error("optional native FFI missing");
      },
    }),
  });
  h.input.end();
  assert.equal(await h.running, 1);
  assert.equal(h.events()[0].reasonCode, "worker-start-failed");
  assert.match(h.errors(), /optional native FFI missing/);
});
